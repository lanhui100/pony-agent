import { mount, type VueWrapper } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { computed, defineComponent, nextTick, ref } from "vue";
import { useTimelineAutoScroll } from "@/lib/useTimelineAutoScroll";

type ZeroRectOptions = {
  zeroLayout?: boolean;
};

type FakeGeometryOptions = {
  clientHeight: number;
  composerHeight: number;
  initialScrollHeight: number;
  initialScrollTop: number;
  zeroLayout?: boolean;
};

type RafHarness = {
  now: () => number;
  pendingCount: () => number;
  flushFrame: (stepMs?: number) => number;
  flushUntilIdle: (maxFrames?: number, stepMs?: number) => {
    framesRun: number;
    exhausted: boolean;
  };
  clear: () => void;
};

type CapturedResizeObserver = {
  callback: ResizeObserverCallback;
  targets: Set<Element>;
  triggerAll: () => void;
  triggerTarget: (target: Element) => void;
  disconnect: ReturnType<typeof vi.fn>;
};

function makeDomRect(
  left: number,
  top: number,
  width: number,
  height: number,
): DOMRect {
  return {
    x: left,
    y: top,
    left,
    top,
    right: left + width,
    bottom: top + height,
    width,
    height,
    toJSON: () => ({
      x: left,
      y: top,
      left,
      top,
      right: left + width,
      bottom: top + height,
      width,
      height,
    }),
  };
}

function makeZeroRect(): DOMRect {
  return makeDomRect(0, 0, 0, 0);
}

function createRafHarness(initialNow = 1000): RafHarness {
  let currentNow = initialNow;
  let nextId = 1;
  const callbacks = new Map<number, FrameRequestCallback>();

  vi.spyOn(performance, "now").mockImplementation(() => currentNow);

  vi.spyOn(window, "requestAnimationFrame").mockImplementation(
    (cb: FrameRequestCallback) => {
      const id = nextId++;
      callbacks.set(id, cb);
      return id;
    },
  );

  vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id: number) => {
    callbacks.delete(id);
  });

  const flushFrame = (stepMs = 16): number => {
    currentNow += stepMs;
    const batch = Array.from(callbacks.entries());
    callbacks.clear();
    for (const [, cb] of batch) {
      cb(currentNow);
    }
    return batch.length;
  };

  const flushUntilIdle = (maxFrames = 60, stepMs = 16) => {
    let framesRun = 0;
    while (callbacks.size > 0 && framesRun < maxFrames) {
      flushFrame(stepMs);
      framesRun += 1;
    }
    return {
      framesRun,
      exhausted: callbacks.size > 0,
    };
  };

  return {
    now: () => currentNow,
    pendingCount: () => callbacks.size,
    flushFrame,
    flushUntilIdle,
    clear: () => {
      callbacks.clear();
    },
  };
}

function installMatchMediaMock(prefersReducedMotion = false) {
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    writable: true,
    value: vi.fn((query: string) => ({
      matches:
        prefersReducedMotion && query.includes("prefers-reduced-motion"),
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(() => false),
    })),
  });
}

function installResizeObserverMock() {
  const instances: CapturedResizeObserver[] = [];

  class MockResizeObserver {
    private readonly record: CapturedResizeObserver;

    constructor(callback: ResizeObserverCallback) {
      const targets = new Set<Element>();
      const disconnect = vi.fn(() => {
        targets.clear();
      });
      this.record = {
        callback,
        targets,
        disconnect,
        triggerAll: () => {
          const entries = Array.from(targets).map(
            (target) =>
              ({
                target,
                contentRect: target.getBoundingClientRect(),
                borderBoxSize: [],
                contentBoxSize: [],
                devicePixelContentBoxSize: [],
              }) as ResizeObserverEntry,
          );
          if (entries.length > 0) {
            callback(entries, this as unknown as ResizeObserver);
          }
        },
        triggerTarget: (target: Element) => {
          if (!targets.has(target)) return;
          callback(
            [
              {
                target,
                contentRect: target.getBoundingClientRect(),
                borderBoxSize: [],
                contentBoxSize: [],
                devicePixelContentBoxSize: [],
              } as ResizeObserverEntry,
            ],
            this as unknown as ResizeObserver,
          );
        },
      };
      instances.push(this.record);
    }

    observe(target: Element) {
      this.record.targets.add(target);
    }

    unobserve(target: Element) {
      this.record.targets.delete(target);
    }

    disconnect() {
      this.record.disconnect();
    }
  }

  vi.stubGlobal("ResizeObserver", MockResizeObserver);

  return {
    instances,
    triggerAll: () => {
      for (const instance of instances) {
        instance.triggerAll();
      }
    },
    triggerTarget: (target: Element) => {
      for (const instance of instances) {
        instance.triggerTarget(target);
      }
    },
  };
}

function createFakeDomGeometry(options: FakeGeometryOptions) {
  let clientHeight = options.clientHeight;
  let composerHeight = options.composerHeight;
  let scrollHeight = options.initialScrollHeight;
  let zeroLayout = options.zeroLayout ?? false;

  const getMaxScrollTop = () => Math.max(scrollHeight - clientHeight, 0);
  const clampScrollTop = (value: number) =>
    Math.max(0, Math.min(value, getMaxScrollTop()));

  let rawScrollTop = clampScrollTop(options.initialScrollTop);
  const scrollTopWrites: number[] = [];

  const viewportEl = document.createElement("div");
  const composerShellEl = document.createElement("div");
  const workspaceContentColumnEl = document.createElement("div");
  const scrollAnchorEl = document.createElement("div");
  const latestUserEl = document.createElement("div");
  const latestAgentEl = document.createElement("div");

  Object.defineProperty(viewportEl, "clientHeight", {
    configurable: true,
    get: () => clientHeight,
  });

  Object.defineProperty(viewportEl, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });

  Object.defineProperty(viewportEl, "scrollTop", {
    configurable: true,
    get: () => rawScrollTop,
    set: (value: number) => {
      scrollTopWrites.push(value);
      rawScrollTop = clampScrollTop(value);
    },
  });

  const scrollToSpy = vi.fn(
    (arg1?: number | ScrollToOptions, arg2?: number) => {
      const nextTop =
        typeof arg1 === "object" && arg1 !== null
          ? arg1.top
          : typeof arg2 === "number"
            ? arg2
            : typeof arg1 === "number"
              ? arg1
              : undefined;
      if (typeof nextTop === "number") {
        scrollTopWrites.push(nextTop);
        rawScrollTop = clampScrollTop(nextTop);
      }
    },
  );

  Object.defineProperty(viewportEl, "scrollTo", {
    configurable: true,
    writable: true,
    value: scrollToSpy,
  });

  viewportEl.getBoundingClientRect = vi.fn(() =>
    zeroLayout ? makeZeroRect() : makeDomRect(0, 0, 800, clientHeight),
  );

  composerShellEl.getBoundingClientRect = vi.fn(() =>
    zeroLayout
      ? makeZeroRect()
      : makeDomRect(0, clientHeight - composerHeight, 800, composerHeight),
  );

  workspaceContentColumnEl.getBoundingClientRect = vi.fn(() =>
    zeroLayout ? makeZeroRect() : makeDomRect(0, 0, 800, scrollHeight),
  );

  scrollAnchorEl.getBoundingClientRect = vi.fn(() => {
    if (zeroLayout) return makeZeroRect();
    const bottom = scrollHeight - rawScrollTop;
    return makeDomRect(0, bottom, 0, 0);
  });

  latestUserEl.getBoundingClientRect = vi.fn(() =>
    zeroLayout ? makeZeroRect() : makeDomRect(0, 100, 800, 60),
  );

  latestAgentEl.getBoundingClientRect = vi.fn(() =>
    zeroLayout ? makeZeroRect() : makeDomRect(0, 180, 800, 120),
  );

  const scrollToBottomSpy = vi.fn((behavior?: ScrollBehavior) => {
    scrollToSpy({ top: scrollHeight, behavior });
  });

  return {
    viewportEl,
    composerShellEl,
    workspaceContentColumnEl,
    scrollAnchorEl,
    latestUserEl,
    latestAgentEl,
    scrollToSpy,
    scrollToBottomSpy,
    scrollTopWrites,
    getScrollTop: () => rawScrollTop,
    getMaxScrollTop,
    getScrollHeight: () => scrollHeight,
    setScrollHeight: (next: number) => {
      scrollHeight = next;
      rawScrollTop = clampScrollTop(rawScrollTop);
    },
    setClientHeight: (next: number) => {
      clientHeight = next;
      rawScrollTop = clampScrollTop(rawScrollTop);
    },
    setComposerHeight: (next: number) => {
      composerHeight = next;
    },
    setRawScrollTop: (next: number) => {
      rawScrollTop = clampScrollTop(next);
    },
    setZeroLayout: ({ zeroLayout: next }: ZeroRectOptions) => {
      zeroLayout = Boolean(next);
    },
  };
}

async function flushMicrotasks(turns = 4) {
  for (let i = 0; i < turns; i += 1) {
    await Promise.resolve();
  }
  await nextTick();
}

describe("useTimelineAutoScroll anchor clamp (AC v1)", () => {
  let wrappers: VueWrapper[] = [];
  let raf: RafHarness;
  let resizeObserver: ReturnType<typeof installResizeObserverMock>;

  beforeEach(() => {
    wrappers = [];
    raf = createRafHarness(1000);
    resizeObserver = installResizeObserverMock();
    installMatchMediaMock(false);
  });

  afterEach(() => {
    for (const wrapper of wrappers) {
      wrapper.unmount();
    }
    wrappers = [];
    raf.clear();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  function mountAutoScroll(geometryOptions: FakeGeometryOptions) {
    const geometry = createFakeDomGeometry(geometryOptions);
    const debugEvents: Array<{
      event: string;
      patch?: Record<string, unknown>;
    }> = [];

    const showDebug = vi.fn(
      (event: string, patch?: Record<string, unknown>) => {
        debugEvents.push({ event, patch });
      },
    );
    const updateFloatingUiPositions = vi.fn();

    const isSubmitting = ref(false);
    const role = ref<"user" | "assistant" | "tool" | "system" | null>(
      "assistant",
    );
    const turnSig = ref("sig-1");
    const layoutSig = ref("layout-1");

    let api!: ReturnType<typeof useTimelineAutoScroll>;

    const Host = defineComponent({
      setup() {
        const timelineScrollAreaRef = ref<{
          scrollToBottom: (behavior?: ScrollBehavior) => void;
          viewportEl: HTMLElement | null;
        } | null>({
          scrollToBottom: geometry.scrollToBottomSpy,
          viewportEl: geometry.viewportEl,
        });
        const scrollAnchorRef = ref<HTMLElement | null>(
          geometry.scrollAnchorEl,
        );
        const composerShellRef = ref<HTMLElement | null>(
          geometry.composerShellEl,
        );
        const workspaceContentColumnRef = ref<HTMLElement | null>(
          geometry.workspaceContentColumnEl,
        );

        api = useTimelineAutoScroll({
          timelineScrollAreaRef,
          scrollAnchorRef,
          composerShellRef,
          workspaceContentColumnRef,
          isSubmitting,
          latestMessageRole: computed(() => role.value),
          latestTurnSignature: computed(() => turnSig.value),
          latestVisibleTurnLayoutSignature: computed(() => layoutSig.value),
          getLatestUserMessageElement: () => geometry.latestUserEl,
          getLatestAgentMessageElement: () => geometry.latestAgentEl,
          showDebug,
          isDebugEnabled: () => true,
          updateFloatingUiPositions,
        });

        return () => null;
      },
    });

    const wrapper = mount(Host);
    wrappers.push(wrapper);

    return {
      wrapper,
      geometry,
      api,
      showDebug,
      debugEvents,
      updateFloatingUiPositions,
      setTurnSignature: (next: string) => {
        turnSig.value = next;
      },
      setLayoutSignature: (next: string) => {
        layoutSig.value = next;
      },
      setSubmitting: (next: boolean) => {
        isSubmitting.value = next;
      },
      setLatestRole: (
        next: "user" | "assistant" | "tool" | "system" | null,
      ) => {
        role.value = next;
      },
    };
  }

  it("AC-1: does not trigger downward scroll when content does not overflow (maxScrollTop === 0) even if anchorRect.bottom > composerTop", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 500,
      initialScrollTop: 0,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    // Sanity check: anchor sits below composerTop (500 > 460) while page is not scrollable
    expect(ctx.geometry.getMaxScrollTop()).toBe(0);
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(
      500,
    );
    expect(ctx.geometry.composerShellEl.getBoundingClientRect().top).toBe(460);

    ctx.debugEvents.length = 0;
    ctx.geometry.scrollToSpy.mockClear();
    ctx.geometry.scrollTopWrites.length = 0;

    resizeObserver.triggerAll();
    ctx.api.handleMarkdownRenderComplete({
      contentLength: 120,
      streaming: true,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    expect(ctx.geometry.getScrollTop()).toBe(0);
    const positiveWrites = ctx.geometry.scrollTopWrites.filter(
      (value) => value > 0,
    );
    expect(positiveWrites).toEqual([]);
    const positiveScrollToCalls = ctx.geometry.scrollToSpy.mock.calls.filter(
      ([arg1, arg2]) => {
        const top =
          typeof arg1 === "object" && arg1 !== null
            ? (arg1.top ?? 0)
            : typeof arg2 === "number"
              ? arg2
              : typeof arg1 === "number"
                ? arg1
                : 0;
        return top > 0;
      },
    );
    expect(positiveScrollToCalls).toEqual([]);
  });

  it("AC-1: clamps anchor targetTop to [0, maxScrollTop] under real geometry without overshooting by composerHeight", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 1400,
      initialScrollTop: 800,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    const maxScrollTop = ctx.geometry.getMaxScrollTop();
    expect(maxScrollTop).toBe(800);
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(
      600,
    );
    expect(ctx.geometry.composerShellEl.getBoundingClientRect().top).toBe(460);

    ctx.debugEvents.length = 0;
    ctx.geometry.scrollTopWrites.length = 0;
    ctx.geometry.scrollToSpy.mockClear();

    // Grow content by 40px -> new maxScrollTop = 840 (must NOT target 840 + 140 = 980)
    ctx.geometry.setScrollHeight(1440);
    ctx.api.handleMarkdownRenderComplete({
      contentLength: 180,
      streaming: true,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(30, 16);

    const newMaxScrollTop = ctx.geometry.getMaxScrollTop();
    expect(newMaxScrollTop).toBe(840);
    expect(ctx.geometry.getScrollTop()).toBe(840);
    for (const writtenTop of ctx.geometry.scrollTopWrites) {
      expect(writtenTop).toBeGreaterThanOrEqual(0);
      expect(writtenTop).toBeLessThanOrEqual(newMaxScrollTop);
    }
  });

  it("AC-2: uses same-frame-compensation in microtask when streaming grows by 48px (2 < 48 <= 96) instead of falling back to rAF", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 1400,
      initialScrollTop: 800,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    // Verify starting pinned-bottom geometry
    expect(ctx.geometry.getScrollTop()).toBe(800);
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(
      600,
    );
    expect(ctx.geometry.composerShellEl.getBoundingClientRect().top).toBe(460);

    ctx.debugEvents.length = 0;
    ctx.geometry.scrollTopWrites.length = 0;
    ctx.geometry.scrollToSpy.mockClear();

    // Streaming content grows by Δh = 48px -> anchorRect.bottom goes from 600 to 648
    ctx.geometry.setScrollHeight(1448);
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(
      648,
    );

    ctx.api.handleMarkdownRenderComplete({
      contentLength: 200,
      streaming: true,
    });

    // Must complete inside microtask queue before any rAF frame is flushed
    await flushMicrotasks();

    expect(
      ctx.debugEvents.some(
        (entry) => entry.event === "queue-scroll-request:same-frame-compensation",
      ),
    ).toBe(true);
    expect(ctx.geometry.getScrollTop()).toBe(848);
  });

  it("AC-3.1: skips anchor compensation on ResizeObserver when already pinned at bottom under real geometry", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 1400,
      initialScrollTop: 800,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    expect(ctx.geometry.getScrollTop()).toBe(800);
    expect(ctx.geometry.getMaxScrollTop()).toBe(800);
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(
      600,
    );
    expect(ctx.geometry.composerShellEl.getBoundingClientRect().top).toBe(460);

    ctx.debugEvents.length = 0;
    ctx.geometry.scrollToSpy.mockClear();
    ctx.geometry.scrollTopWrites.length = 0;

    resizeObserver.triggerAll();
    await flushMicrotasks();
    const { framesRun } = raf.flushUntilIdle(10, 16);

    const eventNames = ctx.debugEvents.map((entry) => entry.event);
    expect(eventNames).toContain("anchor-compensation-scroll:skip");
    expect(eventNames).not.toContain("anchor-compensation-scroll");
    expect(ctx.geometry.scrollToSpy).not.toHaveBeenCalled();
    expect(ctx.geometry.getScrollTop()).toBe(800);
    expect(framesRun).toBeLessThan(3);
  });

  it("AC-3.2: terminates navigation lerp rAF cleanly after >320ms once maxScrollTop is reached", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 1400,
      initialScrollTop: 800,
    });
    await flushMicrotasks();
    raf.flushUntilIdle(10, 16);

    ctx.debugEvents.length = 0;
    ctx.geometry.scrollTopWrites.length = 0;

    // Grow content so a smooth anchor navigation lerp must travel 400px (800 -> 1200)
    ctx.geometry.setScrollHeight(1800);
    expect(ctx.geometry.getMaxScrollTop()).toBe(1200);

    ctx.api.handleLatestTurnSignatureChange("sig-2", "sig-1");
    await flushMicrotasks();

    // Advance rAF frames past the 320ms smooth lerp duration
    const startNow = raf.now();
    let totalFrames = 0;
    while (raf.now() - startNow < 400 && raf.pendingCount() > 0) {
      raf.flushFrame(16);
      totalFrames += 1;
    }

    expect(totalFrames).toBeGreaterThan(0);
    expect(ctx.geometry.getScrollTop()).toBe(1200);

    // Ensure the navigation lerp rAF loop has terminated (no infinite scheduling)
    const remainingAfterDuration = raf.pendingCount();
    expect(remainingAfterDuration).toBe(0);

    const extraFrames = raf.flushFrame(16);
    expect(extraFrames).toBe(0);
    expect(raf.pendingCount()).toBe(0);
    expect(ctx.geometry.getScrollTop()).toBe(1200);
  });

  it("AC-4: preserves jsdom zero-layout fallback and scrolls toward scrollHeight", async () => {
    const ctx = mountAutoScroll({
      clientHeight: 600,
      composerHeight: 140,
      initialScrollHeight: 1400,
      initialScrollTop: 800,
      zeroLayout: true,
    });
    await flushMicrotasks();

    // Confirm zero-layout fallback geometry
    expect(ctx.geometry.scrollAnchorEl.getBoundingClientRect().bottom).toBe(0);
    expect(ctx.geometry.viewportEl.getBoundingClientRect().height).toBe(0);

    ctx.geometry.setScrollHeight(1448);
    ctx.api.handleMarkdownRenderComplete({
      contentLength: 200,
      streaming: true,
    });
    resizeObserver.triggerAll();
    await flushMicrotasks();
    raf.flushUntilIdle(40, 16);

    expect(ctx.geometry.getScrollTop()).toBe(848);
  });
});

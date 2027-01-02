import { nextTick, onBeforeUnmount, onMounted, ref, watch, type ComputedRef, type Ref } from "vue";
import { DEFAULT_SCROLL_INTENT } from "./motion/intent";

type ScrollAreaHandle = {
  scrollToBottom: (behavior?: ScrollBehavior) => void;
  viewportEl: HTMLElement | null;
};

type MarkdownRenderPayload = {
  contentLength: number;
  streaming: boolean;
};

type UseTimelineAutoScrollOptions = {
  timelineScrollAreaRef: Ref<ScrollAreaHandle | null>;
  scrollAnchorRef: Ref<HTMLElement | null>;
  composerShellRef: Ref<HTMLElement | null>;
  workspaceContentColumnRef: Ref<HTMLElement | null>;
  isSubmitting: Ref<boolean>;
  latestMessageRole: ComputedRef<"user" | "assistant" | "tool" | "system" | null>;
  latestTurnSignature: ComputedRef<string>;
  latestVisibleTurnLayoutSignature: ComputedRef<string>;
  getLatestUserMessageElement: () => HTMLElement | null;
  getLatestAgentMessageElement: () => HTMLElement | null;
  showDebug: (event: string, patch?: Record<string, unknown>) => void;
  isDebugEnabled?: () => boolean;
  updateFloatingUiPositions: () => void;
  topInsetPx?: number;
};

type ScrollTargetMode = "anchor" | "latest-user" | "latest-agent";

// 视口阈值单源化：真值在 PDS-SM 的 intent reducer
// （src/lib/motion/intent.ts 的 DEFAULT_SCROLL_INTENT）。
// 其中 pinTolerancePx 另有 CSS 镜像 --pds-pin-tolerance；idleResumeMs 只存在于 reducer，
// 刻意不设 CSS 镜像（避免出现永不消费的令牌）。
// 此处只做投影，禁止再写死数字 —— 否则 reducer 默认值、CSS 令牌、本文件会三处静默分裂。
// 决策见 docs/decisions/0058-pds-budget-reducer-adoption.md。
const AUTO_SCROLL_THRESHOLD_PX = DEFAULT_SCROLL_INTENT.pinTolerancePx;
const PROGRAMMATIC_SCROLL_MAX_MS = 1600;
const USER_SCROLL_IDLE_MS = DEFAULT_SCROLL_INTENT.idleResumeMs;
const SCROLL_LERP_DURATION_MS = 320;
const COMPENSATION_SCROLL_LERP_DURATION_MS = 160;
const SCROLL_LERP_FRAME_STEP_MS = 16;
const MAX_CONTINUOUS_LERP_MS = 2400;
const SCROLL_RAF_STUCK_TIMEOUT_MS = 500;
const AUTO_FOLLOW_MIN_FORWARD_PX = 2;
const STREAMING_RESIZE_FALLBACK_WINDOW_MS = 180;
/// wave-14：流式同帧补偿的最大位移（≈3 行），超过则退回原有缓动路径。
const SAME_FRAME_COMPENSATION_MAX_PX = 96;

function easeOutScroll(t: number): number {
  return 1 - Math.pow(1 - t, 3.2);
}

export function useTimelineAutoScroll(options: UseTimelineAutoScrollOptions) {
  const {
    timelineScrollAreaRef,
    scrollAnchorRef,
    composerShellRef,
    workspaceContentColumnRef,
    isSubmitting,
    latestMessageRole,
    latestTurnSignature,
    latestVisibleTurnLayoutSignature,
    getLatestUserMessageElement,
    getLatestAgentMessageElement,
    showDebug,
    isDebugEnabled,
    updateFloatingUiPositions,
    topInsetPx = 0
  } = options;

  const showScrollToBottom = ref(false);
  const unreadCount = ref(0);
  const scrollQueued = ref(false);
  const streamAutoFollowEnabled = ref(true);
  const scrollAfterPaintFrameId = ref<number | null>(null);

  let scheduledScrollRequestId = 0;
  let contentResizeObserver: ResizeObserver | null = null;
  let autoFollowIdleTimer: ReturnType<typeof setTimeout> | null = null;
  let programmaticScrollActive = false;
  let programmaticScrollTargetMode: ScrollTargetMode = "anchor";
  let programmaticScrollTargetTop = 0;
  let programmaticScrollUntilMs = 0;
  let userScrollOverrideVersion = 0;
  let lastUserPausedSignature = "";
  let contentChangedSincePause = false;
  let lastUserScrollAtMs = 0;
  let navigationLerpRafId: number | null = null;
  let navigationLerpRestartCount = 0;
  let navigationLerpStartMs = 0;
  let navigationLerpStartTop = 0;
  let navigationLerpDistance = 0;
  let navigationLerpTotalStartMs = 0;
  let navigationLerpStartScrollHeight = 0;
  let compensationLerpRafId: number | null = null;
  let compensationLerpStartMs = 0;
  let compensationLerpStartTop = 0;
  let compensationLerpDistance = 0;
  let compensationLerpTotalStartMs = 0;
  let compensationLerpStartScrollHeight = 0;
  let outerCompensationRafId: number | null = null;
  let compensationLerpRestartCount = 0;
  let scrollQueueWatchdogTimer: ReturnType<typeof setTimeout> | null = null;
let layoutDirtyWhileQueued = false;
let contentDirtyWhileAnimating = false;
let isDestroyed = false;
let lastStreamingFollowQueuedAt = Number.NEGATIVE_INFINITY;

// 微观布局变化节流：避免 tool/reasoning 每帧变化都触发补偿滚动
const LAYOUT_CHANGE_THROTTLE_MS = 120;
let lastLayoutCompensationAtMs = 0;

  function getViewport() {
    const viewport = timelineScrollAreaRef.value?.viewportEl ?? null;
    return typeof HTMLElement !== "undefined" && viewport instanceof HTMLElement ? viewport : null;
  }

  function readViewportMetrics(viewport: HTMLElement | null) {
    if (!viewport) {
      return null;
    }

    const scrollTop = viewport.scrollTop;
    const scrollHeight = viewport.scrollHeight;
    const clientHeight = viewport.clientHeight;
    if (![scrollTop, scrollHeight, clientHeight].every((value) => Number.isFinite(value))) {
      return null;
    }

    return {
      scrollTop,
      scrollHeight,
      clientHeight,
      distanceToBottom: scrollHeight - scrollTop - clientHeight
    };
  }

  function clearScrollQueueWatchdog() {
    if (scrollQueueWatchdogTimer != null) {
      clearTimeout(scrollQueueWatchdogTimer);
      scrollQueueWatchdogTimer = null;
    }
  }

  function armScrollQueueWatchdog(requestId: number, behavior: ScrollBehavior, expectedOverrideVersion: number) {
    clearScrollQueueWatchdog();
    scrollQueueWatchdogTimer = setTimeout(() => {
      if (scrollAfterPaintFrameId.value == null) {
        return;
      }

      emit("queue-scroll-request:raf-stuck", {
        requestId,
        behavior,
        expectedOverrideVersion,
        rafId: scrollAfterPaintFrameId.value,
        scheduledScrollRequestId
      });
      window.cancelAnimationFrame(scrollAfterPaintFrameId.value);
      scrollAfterPaintFrameId.value = null;
      scrollQueued.value = false;
      if (!isDestroyed && streamAutoFollowEnabled.value) {
        queueScrollToLatestTurn(behavior, userScrollOverrideVersion);
      }
    }, SCROLL_RAF_STUCK_TIMEOUT_MS);
  }

  function collectMetrics() {
    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    const anchor = scrollAnchorRef.value;
    const composerShell = composerShellRef.value;
    const latestAgentMessage = getLatestAgentMessageElement();
    const anchorTop = anchor?.getBoundingClientRect().top ?? null;
    const anchorBottom = anchor?.getBoundingClientRect().bottom ?? null;
    const composerTop = composerShell?.getBoundingClientRect().top ?? null;
    const latestAgentTop = latestAgentMessage?.getBoundingClientRect().top ?? null;
    return {
      streamAutoFollowEnabled: streamAutoFollowEnabled.value,
      scrollQueued: scrollQueued.value,
      isSubmitting: isSubmitting.value,
      programmaticScrollActive,
      programmaticScrollTargetMode,
      programmaticScrollTargetTop,
      programmaticScrollUntilMs,
      userScrollOverrideVersion,
      lastUserPausedSignature,
      viewportScrollTop: metrics?.scrollTop ?? null,
      viewportScrollHeight: metrics?.scrollHeight ?? null,
      viewportClientHeight: metrics?.clientHeight ?? null,
      distanceToBottom: metrics?.distanceToBottom ?? null,
      anchorTop,
      anchorBottom,
      composerTop,
      anchorToComposerDistance: anchorBottom != null && composerTop != null ? composerTop - anchorBottom : null,
      latestUserTop: getLatestUserMessageElement()?.getBoundingClientRect().top ?? null,
      latestAgentTop,
      targetDelta: metrics != null ? programmaticScrollTargetTop - metrics.scrollTop : null,
      latestVisibleTurnLayoutSignature: latestVisibleTurnLayoutSignature.value,
      viewportResolved: typeof HTMLElement !== "undefined" && viewport instanceof HTMLElement,
      viewportMetricsValid: metrics != null
    };
  }

  function emit(event: string, patch: Record<string, unknown> = {}) {
    // PA-117：关闭态必须在 collectMetrics() 之前短路，否则布局读数仍会发生。
    if (isDebugEnabled && !isDebugEnabled()) {
      return;
    }
    showDebug(event, {
      ...collectMetrics(),
      ...patch
    });
  }

  function isTimelineNearBottom() {
    const metrics = readViewportMetrics(getViewport());
    if (!metrics) {
      return true;
    }

    return metrics.distanceToBottom <= AUTO_SCROLL_THRESHOLD_PX;
  }

  function getAnchorTargetTop(): number {
    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    const anchor = scrollAnchorRef.value;
    const composerShell = composerShellRef.value;
    if (!viewport || !metrics) return 0;
    if (!anchor) return metrics.scrollHeight;
    const anchorRect = anchor.getBoundingClientRect();
    const viewportRect = viewport.getBoundingClientRect();
    const composerTop = composerShell?.getBoundingClientRect().top ?? viewportRect.bottom;
    if (anchorRect.top === viewportRect.top && anchorRect.bottom === viewportRect.bottom) {
      return metrics.scrollHeight;
    }
    const targetTop = metrics.scrollTop + (anchorRect.bottom - composerTop);
    if (!Number.isFinite(targetTop)) {
      emit("anchor-target:invalid", {
        anchorBottom: anchorRect.bottom,
        composerTop,
        fallbackTargetTop: metrics.scrollHeight
      });
      return metrics.scrollHeight;
    }
    const maxScrollTop = Math.max(metrics.scrollHeight - metrics.clientHeight, 0);
    return Math.max(0, Math.min(targetTop, maxScrollTop));
  }

  function getLatestUserTargetTop(): number {
    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    const latestUserMessage = getLatestUserMessageElement();
    if (!viewport || !metrics || !latestUserMessage) {
      return getAnchorTargetTop();
    }

    const userRect = latestUserMessage.getBoundingClientRect();
    const viewportRect = viewport.getBoundingClientRect();
    const targetTop = metrics.scrollTop + (userRect.top - viewportRect.top) - topInsetPx;
    if (!Number.isFinite(targetTop)) {
      emit("latest-user-target:invalid", {
        userTop: userRect.top,
        viewportTop: viewportRect.top,
        fallbackTargetTop: getAnchorTargetTop()
      });
      return getAnchorTargetTop();
    }

    return Math.max(0, Math.min(targetTop, Math.max(metrics.scrollHeight - metrics.clientHeight, 0)));
  }

  function getLatestAgentTargetTop(): number {
    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    const latestAgentMessage = getLatestAgentMessageElement();
    if (!viewport || !metrics || !latestAgentMessage) {
      return getAnchorTargetTop();
    }

    const agentRect = latestAgentMessage.getBoundingClientRect();
    const viewportRect = viewport.getBoundingClientRect();
    const goldenOffset = Math.min(Math.max(metrics.clientHeight * 0.18, 72), 160);
    const targetTop = metrics.scrollTop + (agentRect.top - viewportRect.top) - goldenOffset;
    if (!Number.isFinite(targetTop)) {
      emit("latest-agent-target:invalid", {
        agentTop: agentRect.top,
        viewportTop: viewportRect.top,
        fallbackTargetTop: getAnchorTargetTop()
      });
      return getAnchorTargetTop();
    }

    return Math.max(0, Math.min(targetTop, Math.max(metrics.scrollHeight - metrics.clientHeight, 0)));
  }

  function getTargetTop(mode: ScrollTargetMode) {
    if (mode === "latest-user") {
      return getLatestUserTargetTop();
    }
    if (mode === "latest-agent") {
      return getLatestAgentTargetTop();
    }
    return getAnchorTargetTop();
  }

  function getForwardOnlyAnchorTargetTop(targetTop: number, startTop: number) {
    if (!Number.isFinite(targetTop) || !Number.isFinite(startTop)) {
      return targetTop;
    }

    if (targetTop >= startTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
      return targetTop;
    }

    emit("anchor-target:skip-reverse", {
      targetTop,
      startTop,
      distance: targetTop - startTop
    });
    return startTop;
  }

  function isLatestUserMessageBelowViewport() {
    const viewport = getViewport();
    const latestUserMessage = getLatestUserMessageElement();
    if (!viewport || !latestUserMessage) {
      return false;
    }

    const viewportRect = viewport.getBoundingClientRect();
    const userRect = latestUserMessage.getBoundingClientRect();
    return userRect.top > viewportRect.bottom || userRect.bottom > viewportRect.bottom;
  }

  function shouldShowScrollToLatestButton() {
    if (isLatestUserMessageBelowViewport()) {
      return true;
    }
    const viewport = getViewport();
    const latestAgent = getLatestAgentMessageElement();
    if (!viewport || !latestAgent) {
      return false;
    }
    const latestUser = getLatestUserMessageElement();
    const viewportRect = viewport.getBoundingClientRect();
    const agentRect = latestAgent.getBoundingClientRect();
    if (!latestUser || agentRect.top >= latestUser.getBoundingClientRect().top) {
      return agentRect.top > viewportRect.bottom;
    }
    return false;
  }

  function cancelScrollLerp() {
    if (navigationLerpRafId != null) {
      window.cancelAnimationFrame(navigationLerpRafId);
      navigationLerpRafId = null;
    }
    navigationLerpRestartCount = 0;
    clearScrollQueueWatchdog();
    scrollQueued.value = false;
  }

  function cancelCompensationLerp() {
    if (compensationLerpRafId != null) {
      window.cancelAnimationFrame(compensationLerpRafId);
      compensationLerpRafId = null;
    }
    compensationLerpRestartCount = 0;
  }

  function cancelOuterCompensationRaf() {
    if (outerCompensationRafId != null) {
      window.cancelAnimationFrame(outerCompensationRafId);
      outerCompensationRafId = null;
    }
  }

  function clearAutoFollowIdleTimer() {
    cancelScrollLerp();
    if (autoFollowIdleTimer != null) {
      clearTimeout(autoFollowIdleTimer);
      autoFollowIdleTimer = null;
      emit("idle-resume:cleared");
    }
  }

  function scheduleAnchorCompensationScroll() {
    cancelOuterCompensationRaf();
    outerCompensationRafId = window.requestAnimationFrame(() => {
      outerCompensationRafId = null;
      if (!streamAutoFollowEnabled.value || isDestroyed) {
        return;
      }

      const viewport = getViewport();
      if (!viewport) {
        emit("anchor-compensation-scroll:missing-viewport");
        return;
      }

      const startTop = viewport.scrollTop;
      const anchorTarget = getForwardOnlyAnchorTargetTop(getAnchorTargetTop(), startTop);
      if (!Number.isFinite(anchorTarget)) {
        emit("anchor-compensation-scroll:invalid-target", { targetTop: anchorTarget });
        return;
      }

      const distance = anchorTarget - startTop;
      if (!Number.isFinite(startTop) || !Number.isFinite(distance) || distance < AUTO_FOLLOW_MIN_FORWARD_PX) {
        emit("anchor-compensation-scroll:skip", { targetTop: anchorTarget, startTop, distance });
        return;
      }

      emit("anchor-compensation-scroll", { targetTop: anchorTarget, startTop, distance });

      // 仅在导航滚动未激活时启动补偿滚动，避免竞争
      if (navigationLerpRafId != null || scrollQueued.value) {
        emit("anchor-compensation-scroll:defer", { reason: "navigation-active" });
        return;
      }

      // 补偿缓动运行中时优先平滑重定位（同步 rebase 起点与时间，避免高进度帧瞬间前跳）
      if (compensationLerpRafId != null) {
        if (anchorTarget > programmaticScrollTargetTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
          const previousTargetTop = programmaticScrollTargetTop;
          const currentTop = viewport.scrollTop;
          programmaticScrollTargetTop = anchorTarget;
          programmaticScrollUntilMs = Date.now() + PROGRAMMATIC_SCROLL_MAX_MS;
          compensationLerpStartMs = performance.now();
          compensationLerpStartTop = currentTop;
          compensationLerpDistance = anchorTarget - currentTop;
          compensationLerpStartScrollHeight = viewport.scrollHeight;
          emit("anchor-compensation-scroll:retarget", {
            targetTop: anchorTarget,
            previousTargetTop,
            startTop: currentTop
          });
        }
        return;
      }

      programmaticScrollActive = true;
      programmaticScrollTargetMode = "anchor";
      programmaticScrollTargetTop = anchorTarget;
      programmaticScrollUntilMs = Date.now() + PROGRAMMATIC_SCROLL_MAX_MS;
      compensationLerpRestartCount = 0;

      compensationLerpStartMs = performance.now();
      compensationLerpTotalStartMs = compensationLerpStartMs;
      compensationLerpStartTop = startTop;
      compensationLerpDistance = distance;
      compensationLerpStartScrollHeight = viewport.scrollHeight;
      compensationLerpRafId = window.requestAnimationFrame(function lerp(now: number) {
        if (!streamAutoFollowEnabled.value || isDestroyed) {
          compensationLerpRafId = null;
          compensationLerpRestartCount = 0;
          finalizeProgrammaticScrollCycle();
          return;
        }
        const elapsed = Math.max(now - compensationLerpStartMs, 0);
        const t = Math.min(elapsed / COMPENSATION_SCROLL_LERP_DURATION_MS, 1);
        const eased = easeOutScroll(t);
        viewport.scrollTop = compensationLerpStartTop + compensationLerpDistance * eased;
        if (t < 1) {
          compensationLerpRafId = window.requestAnimationFrame(lerp);
          return;
        }

        const contentGrew = viewport.scrollHeight > compensationLerpStartScrollHeight || contentDirtyWhileAnimating;
        if (contentGrew) {
          contentDirtyWhileAnimating = false;
          const currentTarget = getForwardOnlyAnchorTargetTop(getAnchorTargetTop(), viewport.scrollTop);
          const currentMaxScrollTop = Math.max(viewport.scrollHeight - viewport.clientHeight, 0);
          const reachedMax = currentMaxScrollTop > 0 && currentTarget <= currentMaxScrollTop && viewport.scrollTop >= currentMaxScrollTop - 0.5;
          if (!reachedMax && currentTarget > viewport.scrollTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
            if (now - compensationLerpTotalStartMs < MAX_CONTINUOUS_LERP_MS) {
              compensationLerpRestartCount += 1;
              compensationLerpStartMs = now;
              compensationLerpStartTop = viewport.scrollTop;
              compensationLerpDistance = currentTarget - compensationLerpStartTop;
              compensationLerpStartScrollHeight = viewport.scrollHeight;
              programmaticScrollTargetTop = currentTarget;
              compensationLerpRafId = window.requestAnimationFrame(lerp);
              return;
            }
            viewport.scrollTop = currentTarget;
          }
        }

        compensationLerpRafId = null;
        compensationLerpRestartCount = 0;
        finalizeProgrammaticScrollCycle();
      });
    });
  }

  function flushDeferredFollowIfNeeded(behavior: ScrollBehavior = "auto") {
    if (!streamAutoFollowEnabled.value) {
      layoutDirtyWhileQueued = false;
      contentDirtyWhileAnimating = false;
      return;
    }

    if (!layoutDirtyWhileQueued && !contentDirtyWhileAnimating) {
      return;
    }

    layoutDirtyWhileQueued = false;
    contentDirtyWhileAnimating = false;
    emit("flush-deferred-follow", { behavior });
    if (behavior === "auto") {
      scheduleAnchorCompensationScroll();
      return;
    }
    queueScrollToLatestTurn(behavior, userScrollOverrideVersion);
  }

  function finalizeProgrammaticScrollCycle() {
    programmaticScrollActive = false;
    programmaticScrollTargetMode = "anchor";
    programmaticScrollTargetTop = 0;
    programmaticScrollUntilMs = 0;
    showScrollToBottom.value = false;
    unreadCount.value = 0;
    streamAutoFollowEnabled.value = true;
    lastUserPausedSignature = "";
    contentChangedSincePause = false;
    clearAutoFollowIdleTimer();
    flushDeferredFollowIfNeeded("auto");
  }

  function cancelPendingTimelineScroll(reason = "unspecified") {
    scheduledScrollRequestId += 1;
    scrollQueued.value = false;
    programmaticScrollActive = false;
    programmaticScrollTargetMode = "anchor";
    programmaticScrollTargetTop = 0;
    programmaticScrollUntilMs = 0;
    cancelScrollLerp();
    cancelCompensationLerp();
    cancelOuterCompensationRaf();
    if (scrollAfterPaintFrameId.value != null) {
      window.cancelAnimationFrame(scrollAfterPaintFrameId.value);
      scrollAfterPaintFrameId.value = null;
    }
    clearScrollQueueWatchdog();
    emit("cancel-pending-scroll", { reason });
  }

  function pauseTimelineAutoFollow() {
    userScrollOverrideVersion += 1;
    streamAutoFollowEnabled.value = false;
    lastUserPausedSignature = latestTurnSignature.value;
    contentChangedSincePause = false;
    cancelPendingTimelineScroll("pause-auto-follow");
    emit("pause-auto-follow");
    lastUserScrollAtMs = Date.now();
    if (isSubmitting.value) {
      scheduleAutoFollowIdleResume();
    } else {
      clearAutoFollowIdleTimer();
    }
  }

  function resumeTimelineAutoFollow(behavior: ScrollBehavior = "auto", targetMode: ScrollTargetMode = "anchor") {
    streamAutoFollowEnabled.value = true;
    lastUserPausedSignature = "";
    contentChangedSincePause = false;
    clearAutoFollowIdleTimer();
    emit("resume-auto-follow", { behavior, targetMode });
    queueScrollToLatestTurn(behavior, userScrollOverrideVersion, targetMode);
  }

  function tryRetargetActiveNavigationLerp(targetMode: ScrollTargetMode): "handled" | "not-active" {
    if (
      targetMode !== "anchor" ||
      !programmaticScrollActive ||
      programmaticScrollTargetMode !== "latest-user" ||
      navigationLerpRafId == null
    ) {
      return "not-active";
    }

    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    if (!viewport || !metrics) {
      return "handled";
    }

    const anchorTarget = getAnchorTargetTop();
    if (!Number.isFinite(anchorTarget) || anchorTarget <= programmaticScrollTargetTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
      emit("scroll-to-latest-turn:preserve-latest-user", {
        anchorTarget,
        programmaticScrollTargetTop
      });
      return "handled";
    }

    const previousTargetTop = programmaticScrollTargetTop;
    const currentTop = viewport.scrollTop;
    programmaticScrollTargetMode = "anchor";
    programmaticScrollTargetTop = anchorTarget;
    programmaticScrollUntilMs = Date.now() + PROGRAMMATIC_SCROLL_MAX_MS;
    navigationLerpStartMs = performance.now();
    navigationLerpStartTop = currentTop;
    navigationLerpDistance = anchorTarget - currentTop;
    navigationLerpStartScrollHeight = metrics.scrollHeight;
    emit("scroll-to-latest-turn:retarget-anchor", {
      anchorTarget,
      previousTargetTop,
      startTop: currentTop
    });
    return "handled";
  }

  function queueScrollToLatestTurn(
    behavior: ScrollBehavior = "smooth",
    expectedOverrideVersion = userScrollOverrideVersion,
    targetMode: ScrollTargetMode = "anchor",
    options: { sameFrame?: boolean } = {}
  ) {
    if (tryRetargetActiveNavigationLerp(targetMode) === "handled") {
      return;
    }
    scheduledScrollRequestId += 1;
    const requestId = scheduledScrollRequestId;
    scrollQueued.value = true;
    emit("queue-scroll-request", { requestId, behavior, expectedOverrideVersion, targetMode });
    void nextTick().then(() => {
      if (
        requestId !== scheduledScrollRequestId ||
        expectedOverrideVersion !== userScrollOverrideVersion ||
        !streamAutoFollowEnabled.value
      ) {
        if (requestId === scheduledScrollRequestId) {
          scrollQueued.value = false;
        }
        emit("queue-scroll-request:cancelled-before-raf", { requestId, behavior, expectedOverrideVersion, targetMode });
        return;
      }
      // wave-14：流式期的**同帧补偿**。内容在同一帧内增长（Vue flush 后本微任务仍早于 paint），
      // 若把对齐推迟到 rAF，会留下「先生长、后追赶」的一帧位移 —— 状态条位于消息流最下方时
      // 即表现为逐行 ±1 行的抖动（wave-11 基线实测 44 次方向反转 / ±23.8px）。
      // 小位移（≤ 3 行）且跟随开启时直接在本微任务内对齐，paint 时已是补偿后的位置。
      if (options.sameFrame && targetMode === "anchor") {
        const viewport = getViewport();
        const metrics = readViewportMetrics(viewport);
        if (viewport && metrics) {
          const rawTarget = getForwardOnlyAnchorTargetTop(getAnchorTargetTop(), metrics.scrollTop);
          const distance = rawTarget - metrics.scrollTop;
          if (Number.isFinite(distance) && distance > AUTO_FOLLOW_MIN_FORWARD_PX && distance <= SAME_FRAME_COMPENSATION_MAX_PX) {
            viewport.scrollTop = rawTarget;
            emit("queue-scroll-request:same-frame-compensation", {
              requestId,
              targetMode,
              distance,
              scrollTop: rawTarget
            });
            scrollQueued.value = false;
            return;
          }
        }
      }

      if (scrollAfterPaintFrameId.value != null) {
        emit("queue-scroll-request:replace-pending-raf", {
          requestId,
          behavior,
          expectedOverrideVersion,
          targetMode,
          previousRafId: scrollAfterPaintFrameId.value
        });
        window.cancelAnimationFrame(scrollAfterPaintFrameId.value);
        scrollAfterPaintFrameId.value = null;
        clearScrollQueueWatchdog();
      }

      if (isDestroyed) {
        if (requestId === scheduledScrollRequestId) {
          scrollQueued.value = false;
        }
        return;
      }

      if (behavior === "smooth") {
        const viewport = getViewport();
        if (viewport) {
          scrollQueued.value = false;
          const startTop = viewport.scrollTop;
          const rawTargetTop = getTargetTop(targetMode);
          const targetTop =
            targetMode === "anchor" ? getForwardOnlyAnchorTargetTop(rawTargetTop, startTop) : rawTargetTop;

          if (!Number.isFinite(targetTop)) {
            emit("scroll-to-latest-turn:invalid-target", { requestId, behavior, targetMode, targetTop });
            finalizeProgrammaticScrollCycle();
            return;
          }

          programmaticScrollActive = true;
          programmaticScrollTargetMode = targetMode;
          programmaticScrollTargetTop = targetTop;
          programmaticScrollUntilMs = Date.now() + PROGRAMMATIC_SCROLL_MAX_MS;
          emit("scroll-to-latest-turn", {
            requestId,
            behavior,
            targetMode,
            targetTop,
            expiresAt: programmaticScrollUntilMs
          });

          cancelScrollLerp();
          cancelCompensationLerp();
          const distance = targetTop - startTop;
          if (!Number.isFinite(startTop) || !Number.isFinite(distance)) {
            emit("scroll-to-latest-turn:invalid-distance", { requestId, behavior, targetMode, startTop, targetTop });
            finalizeProgrammaticScrollCycle();
            return;
          }
          if (distance < 5) {
            emit("scroll-to-latest-turn:skip-reverse-or-small", {
              requestId,
              behavior,
              targetMode,
              startTop,
              targetTop,
              distance
            });
            finalizeProgrammaticScrollCycle();
            return;
          }

          if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
            viewport.scrollTo({ top: targetTop, behavior: "auto" });
            finalizeProgrammaticScrollCycle();
            return;
          }

          navigationLerpStartMs = performance.now();
          navigationLerpTotalStartMs = navigationLerpStartMs;
          navigationLerpStartTop = startTop;
          navigationLerpDistance = distance;
          navigationLerpStartScrollHeight = viewport.scrollHeight;
          navigationLerpRestartCount = 0;
          let isFirstFrame = true;
          navigationLerpRafId = window.requestAnimationFrame(function lerp(now: number) {
            if (!streamAutoFollowEnabled.value || expectedOverrideVersion !== userScrollOverrideVersion || isDestroyed) {
              navigationLerpRestartCount = 0;
              navigationLerpRafId = null;
              finalizeProgrammaticScrollCycle();
              return;
            }
            if (isFirstFrame) {
              isFirstFrame = false;
              if (now - navigationLerpStartMs < SCROLL_LERP_FRAME_STEP_MS) {
                navigationLerpStartMs = now - SCROLL_LERP_FRAME_STEP_MS;
              }
            }
            const elapsed = Math.max(now - navigationLerpStartMs, 0);
            const t = Math.min(elapsed / SCROLL_LERP_DURATION_MS, 1);
            const eased = easeOutScroll(t);
            viewport.scrollTop = navigationLerpStartTop + navigationLerpDistance * eased;
            if (t < 1) {
              navigationLerpRafId = window.requestAnimationFrame(lerp);
              return;
            }

            const contentGrew = viewport.scrollHeight > navigationLerpStartScrollHeight || contentDirtyWhileAnimating;
            if (contentGrew) {
              contentDirtyWhileAnimating = false;
              const activeTargetMode = programmaticScrollTargetMode;
              const rawFinalTarget = getTargetTop(activeTargetMode);
              const finalTarget =
                activeTargetMode === "anchor"
                  ? getForwardOnlyAnchorTargetTop(rawFinalTarget, viewport.scrollTop)
                  : rawFinalTarget;
              const currentMaxScrollTop = Math.max(viewport.scrollHeight - viewport.clientHeight, 0);
              const reachedMax = currentMaxScrollTop > 0 && finalTarget <= currentMaxScrollTop && viewport.scrollTop >= currentMaxScrollTop - 0.5;
              if (!reachedMax && finalTarget > viewport.scrollTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
                if (now - navigationLerpTotalStartMs < MAX_CONTINUOUS_LERP_MS) {
                  navigationLerpRestartCount += 1;
                  navigationLerpStartMs = now;
                  navigationLerpStartTop = viewport.scrollTop;
                  navigationLerpDistance = finalTarget - navigationLerpStartTop;
                  navigationLerpStartScrollHeight = viewport.scrollHeight;
                  programmaticScrollTargetTop = finalTarget;
                  navigationLerpRafId = window.requestAnimationFrame(lerp);
                  return;
                }
                viewport.scrollTop = finalTarget;
              }
            }

            navigationLerpRestartCount = 0;
            navigationLerpRafId = null;
            finalizeProgrammaticScrollCycle();
          });
          return;
        }
      }

      scrollAfterPaintFrameId.value = window.requestAnimationFrame(() => {
        clearScrollQueueWatchdog();
        if (
          requestId !== scheduledScrollRequestId ||
          expectedOverrideVersion !== userScrollOverrideVersion ||
          !streamAutoFollowEnabled.value
        ) {
          if (requestId === scheduledScrollRequestId) {
            scrollQueued.value = false;
            scrollAfterPaintFrameId.value = null;
          }
            emit("queue-scroll-request:cancelled-in-raf", { requestId, behavior, expectedOverrideVersion, targetMode });
            return;
          }

          scrollAfterPaintFrameId.value = null;
          scrollQueued.value = false;
          const scrollArea = timelineScrollAreaRef.value;
          const viewport = getViewport();
          if (viewport) {
            const startTop = viewport.scrollTop;
            const rawTargetTop = getTargetTop(targetMode);
            const targetTop =
              targetMode === "anchor" ? getForwardOnlyAnchorTargetTop(rawTargetTop, startTop) : rawTargetTop;

            if (!Number.isFinite(targetTop)) {
              emit("scroll-to-latest-turn:invalid-target", { requestId, behavior, targetMode, targetTop });
              finalizeProgrammaticScrollCycle();
              return;
            }

            programmaticScrollActive = true;
            programmaticScrollTargetMode = targetMode;
            programmaticScrollTargetTop = targetTop;
            programmaticScrollUntilMs = Date.now() + PROGRAMMATIC_SCROLL_MAX_MS;
            emit("scroll-to-latest-turn", {
              requestId,
              behavior,
              targetMode,
              targetTop,
              expiresAt: programmaticScrollUntilMs
            });

            if (behavior === "auto") {
              if (targetMode === "anchor" && targetTop <= startTop + AUTO_FOLLOW_MIN_FORWARD_PX) {
                emit("scroll-to-latest-turn:skip-reverse-auto", { requestId, targetMode, targetTop, startTop });
                finalizeProgrammaticScrollCycle();
                return;
              }
              viewport.scrollTo({ top: targetTop, behavior: "auto" });
              finalizeProgrammaticScrollCycle();
              return;
            }

            cancelScrollLerp();
            cancelCompensationLerp();
            const distance = targetTop - startTop;
            if (!Number.isFinite(startTop) || !Number.isFinite(distance)) {
              emit("scroll-to-latest-turn:invalid-distance", { requestId, behavior, targetMode, startTop, targetTop });
              finalizeProgrammaticScrollCycle();
              return;
            }
            if (distance < 5) {
              emit("scroll-to-latest-turn:skip-reverse-or-small", {
                requestId,
                behavior,
                targetMode,
                startTop,
                targetTop,
                distance
              });
              finalizeProgrammaticScrollCycle();
              return;
            }

            if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
              viewport.scrollTo({ top: targetTop, behavior: "auto" });
              finalizeProgrammaticScrollCycle();
              return;
            }

            let lerpStartMs = performance.now();
            let lerpStartTop = startTop;
            let lerpDistance = distance;
            navigationLerpRestartCount = 0;
            navigationLerpRafId = window.requestAnimationFrame(function lerp(now: number) {
              if (!streamAutoFollowEnabled.value || expectedOverrideVersion !== userScrollOverrideVersion) {
                navigationLerpRestartCount = 0;
                navigationLerpRafId = null;
                finalizeProgrammaticScrollCycle();
                return;
              }
              const elapsed = now - lerpStartMs;
              const t = Math.min(elapsed / SCROLL_LERP_DURATION_MS, 1);
              const eased = easeOutScroll(t);
              viewport.scrollTop = lerpStartTop + lerpDistance * eased;
              if (t < 1) {
                navigationLerpRafId = window.requestAnimationFrame(lerp);
                return;
              }

              const maxScrollTop = Math.max(viewport.scrollHeight - viewport.clientHeight, 0);
              const rawFinalTarget = getTargetTop(targetMode);
              const finalTarget =
                targetMode === "anchor" ? getForwardOnlyAnchorTargetTop(rawFinalTarget, viewport.scrollTop) : rawFinalTarget;
              if (finalTarget > viewport.scrollTop + 5 && viewport.scrollTop < maxScrollTop) {
                if (navigationLerpRestartCount < 3) {
                  navigationLerpRestartCount += 1;
                  lerpStartMs = performance.now();
                  lerpStartTop = viewport.scrollTop;
                  lerpDistance = finalTarget - lerpStartTop;
                  navigationLerpRafId = window.requestAnimationFrame(lerp);
                  return;
                }
                viewport.scrollTo({ top: finalTarget, behavior: "auto" });
              }

              navigationLerpRestartCount = 0;
              navigationLerpRafId = null;
              finalizeProgrammaticScrollCycle();
            });
        } else if (scrollArea && typeof scrollArea.scrollToBottom === "function") {
          emit("scroll-to-latest-turn:fallback", { requestId, behavior, targetMode });
          scrollArea.scrollToBottom(behavior);
        }
      });
      armScrollQueueWatchdog(requestId, behavior, expectedOverrideVersion);
    });
  }

  function handleTimelineViewportScroll() {
    updateFloatingUiPositions();
    const viewport = getViewport();
    const metrics = readViewportMetrics(viewport);
    if (programmaticScrollActive && viewport) {
      if (navigationLerpRafId != null || compensationLerpRafId != null) {
        emit("viewport-scroll:programmatic-lerp-progress", {
          targetMode: programmaticScrollTargetMode,
          targetDelta: metrics != null ? programmaticScrollTargetTop - metrics.scrollTop : null
        });
        return;
      }

      const nearBottom = isTimelineNearBottom();
      const reachedProgrammaticTarget = programmaticScrollTargetMode === "anchor"
        ? nearBottom || (metrics != null && metrics.scrollTop >= Math.max(programmaticScrollTargetTop - metrics.clientHeight - AUTO_SCROLL_THRESHOLD_PX, 0))
        : metrics != null && Math.abs(programmaticScrollTargetTop - metrics.scrollTop) <= 12;
      const programmaticScrollExpired = Date.now() >= programmaticScrollUntilMs;
      if (!reachedProgrammaticTarget && !programmaticScrollExpired) {
        emit("viewport-scroll:programmatic-progress", {
          reachedProgrammaticTarget,
          programmaticScrollExpired,
          targetMode: programmaticScrollTargetMode,
          targetDelta: metrics != null ? programmaticScrollTargetTop - metrics.scrollTop : null
        });
        return;
      }

      programmaticScrollActive = false;
      programmaticScrollTargetTop = 0;
      programmaticScrollUntilMs = 0;
      if (reachedProgrammaticTarget) {
        streamAutoFollowEnabled.value = true;
        lastUserPausedSignature = "";
        contentChangedSincePause = false;
        clearAutoFollowIdleTimer();
        emit("viewport-scroll:programmatic-complete", {
          targetMode: programmaticScrollTargetMode,
          targetDelta: metrics != null ? programmaticScrollTargetTop - metrics.scrollTop : null
        });
        return;
      }

      emit("viewport-scroll:programmatic-expired", {
        targetMode: programmaticScrollTargetMode,
        targetDelta: metrics != null ? programmaticScrollTargetTop - metrics.scrollTop : null
      });
    }

    const distanceFromBottom = metrics?.distanceToBottom ?? 0;

    if (isTimelineNearBottom()) {
      streamAutoFollowEnabled.value = true;
      showScrollToBottom.value = false;
      unreadCount.value = 0;
      lastUserPausedSignature = "";
      contentChangedSincePause = false;
      lastUserScrollAtMs = 0;
      clearAutoFollowIdleTimer();
      emit("viewport-scroll:near-bottom");
      return;
    }

    showScrollToBottom.value = shouldShowScrollToLatestButton();

    lastUserScrollAtMs = Date.now();
    emit("viewport-scroll:user-away-from-bottom", {
      distanceFromBottom,
      latestUserBelowViewport: showScrollToBottom.value,
      showScrollToBottom: showScrollToBottom.value
    });
    pauseTimelineAutoFollow();
  }

  function handleTimelineUserScrollIntent() {
    emit("user-scroll-intent:wheel-or-touchstart");
    lastUserScrollAtMs = Date.now();
    updateFloatingUiPositions();
    if (isTimelineNearBottom()) {
      cancelPendingTimelineScroll("user-scroll-intent");
    } else {
      pauseTimelineAutoFollow();
    }
  }

  function handleTimelinePointerIntent() {
    emit("user-scroll-intent:pointerdown");
    cancelPendingTimelineScroll("pointer-intent");
  }

  function handleTimelineKeyboardIntent(event: KeyboardEvent) {
    const target = event.target as HTMLElement | null;
    const isEditableTarget =
      target instanceof HTMLTextAreaElement ||
      target instanceof HTMLInputElement ||
      target?.isContentEditable === true;
    if (isEditableTarget) {
      return;
    }

    if (!["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "].includes(event.key)) {
      return;
    }

    emit("user-scroll-intent:keyboard", { key: event.key });
    cancelPendingTimelineScroll("keyboard-intent");
  }

  function handleScrollToBottom() {
    showScrollToBottom.value = false;
    unreadCount.value = 0;
    resumeTimelineAutoFollow("smooth", "latest-agent");
  }

  function handleMarkdownRenderComplete(payload: MarkdownRenderPayload) {
    if (!payload.streaming && !isSubmitting.value) {
      emit("markdown-render-complete:skip", {
        reason: "not-streaming-and-not-submitting",
        contentLength: payload.contentLength
      });
      return;
    }

    if (!streamAutoFollowEnabled.value) {
      return;
    }

    if (scrollQueued.value) {
      layoutDirtyWhileQueued = true;
      emit("markdown-render-complete:defer", { reason: "scroll-queued" });
      return;
    }

    if (programmaticScrollActive) {
      contentDirtyWhileAnimating = true;
      emit("markdown-render-complete:defer", { reason: "programmatic-scroll-active" });
      return;
    }

    emit("markdown-render-complete:queue-follow");
    if (payload.streaming) {
      lastStreamingFollowQueuedAt = Date.now();
    }
    queueScrollToLatestTurn("smooth", userScrollOverrideVersion, "anchor", {
      sameFrame: payload.streaming
    });
  }

  function scheduleAutoFollowIdleResume() {
    clearAutoFollowIdleTimer();
    emit("idle-resume:scheduled", { delayMs: USER_SCROLL_IDLE_MS });
    autoFollowIdleTimer = setTimeout(() => {
      autoFollowIdleTimer = null;
      const idleMs = Date.now() - (lastUserScrollAtMs || Date.now());
      if (
        idleMs >= USER_SCROLL_IDLE_MS &&
        isSubmitting.value &&
        !streamAutoFollowEnabled.value &&
        contentChangedSincePause &&
        latestTurnSignature.value &&
        latestTurnSignature.value !== lastUserPausedSignature
      ) {
        emit("idle-resume:resuming-after-idle");
        resumeTimelineAutoFollow("auto");
      }
    }, USER_SCROLL_IDLE_MS);
  }

  function setupContentResizeObserver() {
    teardownContentResizeObserver();
    const contentColumn = workspaceContentColumnRef.value;
    if (!contentColumn || typeof ResizeObserver === "undefined") return;

    contentResizeObserver = new ResizeObserver(() => {
      if (!streamAutoFollowEnabled.value) {
        emit("resize-observer:skip", { reason: "follow-disabled" });
        return;
      }
      if (scrollQueued.value) {
        layoutDirtyWhileQueued = true;
        emit("resize-observer:defer", { reason: "scroll-queued" });
        return;
      }
      if (programmaticScrollActive) {
        contentDirtyWhileAnimating = true;
        emit("resize-observer:defer", { reason: "programmatic-scroll-active" });
        return;
      }
      if (isSubmitting.value && Date.now() - lastStreamingFollowQueuedAt <= STREAMING_RESIZE_FALLBACK_WINDOW_MS) {
        emit("resize-observer:skip", { reason: "recent-stream-follow" });
        return;
      }
      emit("resize-observer:queue-scroll", { behavior: "auto" });
      scheduleAnchorCompensationScroll();
    });
    contentResizeObserver.observe(contentColumn);
  }

  function teardownContentResizeObserver() {
    if (contentResizeObserver) {
      contentResizeObserver.disconnect();
      contentResizeObserver = null;
    }
  }

  function setAutoFollowEnabled() {
    streamAutoFollowEnabled.value = true;
  }

  function handleLatestTurnSignatureChange(signature: string, previousSignature: string | undefined) {
    if (signature === previousSignature) {
      return;
    }

    emit("latest-turn-signature:changed", { signature, previousSignature });
    void nextTick().then(() => {
      if (!streamAutoFollowEnabled.value) {
        if (signature !== lastUserPausedSignature) {
          contentChangedSincePause = true;
        }
        if (
          lastUserScrollAtMs > 0 &&
          isSubmitting.value &&
          autoFollowIdleTimer == null &&
          contentChangedSincePause &&
          signature !== lastUserPausedSignature &&
          Date.now() - lastUserScrollAtMs >= USER_SCROLL_IDLE_MS
        ) {
          emit("latest-turn-signature:resume-after-idle-content");
          resumeTimelineAutoFollow("auto", "anchor");
          return;
        }
        emit("latest-turn-signature:follow-disabled", { signature, previousSignature });
        return;
      }

      const isStreamingAssistantUpdate = isSubmitting.value && latestMessageRole.value === "assistant";
      const targetMode: ScrollTargetMode = latestMessageRole.value === "user" ? "latest-user" : "anchor";
      // 流式更新也使用 smooth (lerp) 而非 auto (instant jump)，
      // 避免每 60ms stream tick 瞬间跳转导致的抖动感。
      const behavior: ScrollBehavior = "smooth";
      if (isStreamingAssistantUpdate) {
        lastStreamingFollowQueuedAt = Date.now();
      }
      emit("latest-turn-signature:queue-follow-scroll", {
        signature,
        previousSignature,
        targetMode,
        behavior,
        streamingAssistantUpdate: isStreamingAssistantUpdate
      });
      queueScrollToLatestTurn(behavior, userScrollOverrideVersion, targetMode, {
        sameFrame: isStreamingAssistantUpdate
      });
    });
  }

  function handleSubmittingChange(submitting: boolean, wasSubmitting: boolean) {
    if (submitting) {
      streamAutoFollowEnabled.value = true;
    }
    if (!submitting) {
      clearAutoFollowIdleTimer();
      cancelScrollLerp();
    }
    emit("is-submitting:changed", { submitting });
    if (wasSubmitting && !submitting && streamAutoFollowEnabled.value && latestTurnSignature.value) {
      emit("is-submitting:terminal-follow-skip", {
        reason: "avoid-terminal-smooth-follow"
      });
    }
  }

  function handleMessageCountChange(newLen: number, oldLen: number | undefined) {
    if (newLen === oldLen || oldLen == null) return;
    if (newLen < oldLen) {
      unreadCount.value = 0;
      return;
    }
    if (!streamAutoFollowEnabled.value) {
      unreadCount.value += newLen - oldLen;
      showScrollToBottom.value = shouldShowScrollToLatestButton();
      return;
    }

    if (latestMessageRole.value === "user") {
      emit("message-count:user-message-follow", { newLen, oldLen });
      queueScrollToLatestTurn("smooth", userScrollOverrideVersion, "latest-user");
    }
  }

  function handleVisibleTurnLayoutChange(signature: string, previousSignature: string | undefined) {
    if (!signature || signature === previousSignature) {
      return;
    }

    // 节流：微观变化（tool 状态、reasoning 增量）不应当每帧触发补偿滚动，
    // 只在足够时间间隔后响应，避免频繁 scrollTop 调整导致用户感知跳变。
    const now = Date.now();
    if (now - lastLayoutCompensationAtMs < LAYOUT_CHANGE_THROTTLE_MS) {
      emit("visible-turn-layout:throttled", { signature, previousSignature, sinceLastMs: now - lastLayoutCompensationAtMs });
      return;
    }
    lastLayoutCompensationAtMs = now;

    emit("visible-turn-layout:changed", { signature, previousSignature });
    if (!streamAutoFollowEnabled.value) {
      emit("visible-turn-layout:skip", { reason: "follow-disabled", signature, previousSignature });
      return;
    }
    if (scrollQueued.value) {
      layoutDirtyWhileQueued = true;
      emit("visible-turn-layout:defer", { reason: "scroll-queued", signature, previousSignature });
      return;
    }
    if (programmaticScrollActive) {
      contentDirtyWhileAnimating = true;
      emit("visible-turn-layout:defer", { reason: "programmatic-scroll-active", signature, previousSignature });
      return;
    }

    emit("visible-turn-layout:queue-follow", { signature, previousSignature });
    scheduleAnchorCompensationScroll();
  }

  watch(
    () => timelineScrollAreaRef.value?.viewportEl ?? null,
    (viewport, previousViewport) => {
      const previousElement = previousViewport instanceof HTMLElement ? previousViewport : null;
      const viewportElement = viewport instanceof HTMLElement ? viewport : null;
      if (previousElement) {
        previousElement.removeEventListener("scroll", handleTimelineViewportScroll);
        previousElement.removeEventListener("wheel", handleTimelineUserScrollIntent);
        previousElement.removeEventListener("touchstart", handleTimelineUserScrollIntent);
        previousElement.removeEventListener("pointerdown", handleTimelinePointerIntent);
      }
      if (viewportElement) {
        viewportElement.style.scrollBehavior = "auto";
        viewportElement.addEventListener("scroll", handleTimelineViewportScroll, { passive: true });
        viewportElement.addEventListener("wheel", handleTimelineUserScrollIntent, { passive: true });
        viewportElement.addEventListener("touchstart", handleTimelineUserScrollIntent, { passive: true });
        viewportElement.addEventListener("pointerdown", handleTimelinePointerIntent, { passive: true });
      }
      handleTimelineViewportScroll();
    },
    { flush: "post" }
  );

  watch(latestVisibleTurnLayoutSignature, handleVisibleTurnLayoutChange, { flush: "post" });

  onMounted(() => {
    window.addEventListener("keydown", handleTimelineKeyboardIntent, true);
    setupContentResizeObserver();
    handleTimelineViewportScroll();
    queueScrollToLatestTurn("auto");
  });

  onBeforeUnmount(() => {
    isDestroyed = true;
    window.removeEventListener("keydown", handleTimelineKeyboardIntent, true);
    const viewport = getViewport();
    if (viewport) {
      viewport.removeEventListener("scroll", handleTimelineViewportScroll);
      viewport.removeEventListener("wheel", handleTimelineUserScrollIntent);
      viewport.removeEventListener("touchstart", handleTimelineUserScrollIntent);
      viewport.removeEventListener("pointerdown", handleTimelinePointerIntent);
    }
    if (scrollAfterPaintFrameId.value != null) {
      window.cancelAnimationFrame(scrollAfterPaintFrameId.value);
    }
    clearScrollQueueWatchdog();
    cancelScrollLerp();
    cancelCompensationLerp();
    cancelOuterCompensationRaf();
    clearAutoFollowIdleTimer();
    teardownContentResizeObserver();
  });

  return {
    showScrollToBottom,
    unreadCount,
    scrollQueued,
    streamAutoFollowEnabled,
    handleScrollToBottom,
    handleMarkdownRenderComplete,
    handleLatestTurnSignatureChange,
    handleSubmittingChange,
    handleMessageCountChange,
    setAutoFollowEnabled,
    collectMetrics
  };
}

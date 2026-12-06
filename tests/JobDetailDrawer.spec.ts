import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick } from "vue";
import { flushPromises, mount } from "@vue/test-utils";
import JobDetailDrawer from "@/components/jobs/JobDetailDrawer.vue";
import {
  countOutputLines,
  formatJobElapsed,
  formatJobStatusZh,
  sanitizeJobOutput,
} from "@/lib/jobOutputSanitizer";
import type { BackgroundJobItem } from "@/types/jobs";

const tauriMocks = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockIsTauriAvailable: vi.fn(),
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.mockSafeInvoke,
  isTauriAvailable: tauriMocks.mockIsTauriAvailable,
}));

function makeJob(partial: Partial<BackgroundJobItem> = {}): BackgroundJobItem {
  return {
    job_id: partial.job_id ?? "job-1",
    pid: partial.pid ?? 12345,
    kind: partial.kind ?? "owned",
    command: partial.command ?? "cargo test --workspace",
    description: partial.description ?? "后台回归测试",
    status: partial.status ?? "running",
    started_at: partial.started_at ?? Math.floor(Date.now() / 1000) - 12,
  };
}

describe("jobOutputSanitizer", () => {
  it("strips ANSI CSI/OSC/DCS/nF/C1/Bidi sequences, preserves CR-before-clear, and expands tabs", () => {
    const raw =
      "\x1b[32mPASS\x1b[0m\tunit\r\n" +
      "Downloading 10%\rDownloading 50%\rDownloading 100%\r\x1b[K\n" +
      "\x1b]0;title\x07\x1bPtmux;payload\x1b\\\x1b(B\u009b31m\u202eclean\n";
    expect(sanitizeJobOutput(raw)).toBe("PASS    unit\nDownloading 100%\nclean\n");
  });

  it("counts lines accurately without inflating trailing newline", () => {
    expect(countOutputLines("")).toBe(0);
    expect(countOutputLines("a\n")).toBe(1);
    expect(countOutputLines("a\nb\nc\n")).toBe(3);
    expect(countOutputLines("a\nb")).toBe(2);
  });

  it("formats wire job statuses and elapsed durations", () => {
    expect(formatJobStatusZh("running")).toBe("运行中");
    expect(formatJobStatusZh("completed")).toBe("已完成");
    expect(formatJobStatusZh("killed")).toBe("已终止");
    expect(formatJobStatusZh("failed")).toBe("失败");
    expect(formatJobElapsed(100, 100)).toBe("");
    expect(formatJobElapsed(100, 145)).toBe("45s");
    expect(formatJobElapsed(100, 225)).toBe("2m5s");
    expect(formatJobElapsed(100, 3760)).toBe("1h1m");
  });
});

describe("JobDetailDrawer", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.clearAllMocks();
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue({
      job_id: "job-1",
      status: "completed",
      output: "\x1b[32mline-1\x1b[0m\nline-2\n",
      cursor: 24,
      exit_code: 0,
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders sanitized output, line count, wrap/wide/command toggles, and Escape close", async () => {
    const longCommand = `${"echo step && ".repeat(15)}done`;
    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({ command: longCommand, status: "completed" }),
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    expect(wrapper.get('[data-testid="job-detail-status"]').text()).toContain("已完成");
    expect(wrapper.get('[data-testid="job-detail-output"]').text()).toBe("line-1\nline-2");
    expect(wrapper.get('[data-testid="job-detail-line-count"]').text()).toContain("2 行");

    // 切换折行
    expect(wrapper.get('[data-testid="job-detail-wrap-toggle"]').text()).toContain("自动折行");
    await wrapper.get('[data-testid="job-detail-wrap-toggle"]').trigger("click");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-wrap-toggle"]').text()).toContain("横向滚动");
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre");

    // 切换宽屏
    expect(wrapper.get('[data-testid="job-detail-drawer"]').classes()).toContain("max-w-[760px]");
    await wrapper.get('[data-testid="job-detail-wide-toggle"]').trigger("click");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-drawer"]').classes()).toContain("max-w-[92vw]");

    // 展开/收起长命令
    expect(wrapper.get('[data-testid="job-detail-command"]').classes()).toContain("line-clamp-2");
    await wrapper.get('[data-testid="job-detail-command-toggle"]').trigger("click");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-command"]').classes()).toContain("whitespace-pre-wrap");

    // Escape 关闭
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(wrapper.emitted("close")).toHaveLength(1);
    wrapper.unmount();
  });

  it("pauses follow-tail when scrolled up and resets copy state on job switch", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({ job_id: "job-1", status: "completed" }),
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    // 等待 scrollOutputToBottom 的 requestAnimationFrame 守卫复位，避免 CI 时序抖动
    await new Promise((resolve) => setTimeout(resolve, 32));

    // 模拟向上滚动远离底部 -> 暂停跟随并出现「回到底部」按钮
    const pre = wrapper.get('[data-testid="job-detail-output"]').element as HTMLElement;
    Object.defineProperty(pre, "scrollHeight", { value: 1000, configurable: true });
    Object.defineProperty(pre, "clientHeight", { value: 200, configurable: true });
    Object.defineProperty(pre, "scrollTop", { value: 100, writable: true, configurable: true });
    await wrapper.get('[data-testid="job-detail-output"]').trigger("scroll");

    expect(wrapper.get('[data-testid="job-detail-follow-state"]').text()).toContain("已暂停跟随");
    const backBtn = wrapper.get('[data-testid="job-detail-follow-bottom"]');
    await backBtn.trigger("click");
    expect(wrapper.get('[data-testid="job-detail-follow-state"]').text()).toContain("自动跟随");

    // 复制输出后立即切换 job，必须重置「已复制」状态
    await wrapper.get('[data-testid="job-detail-copy-output"]').trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith("line-1\nline-2\n");
    expect(wrapper.get('[data-testid="job-detail-copy-output"]').text()).toContain("已复制");

    await wrapper.setProps({ job: makeJob({ job_id: "job-2", status: "completed" }) });
    await flushPromises();
    expect(wrapper.get('[data-testid="job-detail-copy-output"]').text()).toContain("复制输出");
    wrapper.unmount();
  });
});

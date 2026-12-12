import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { nextTick } from "vue";
import { flushPromises, mount } from "@vue/test-utils";
import JobDetailDrawer from "@/components/jobs/JobDetailDrawer.vue";
import {
  countOutputLines,
  formatJobElapsed,
  formatJobStatusZh,
  parseJobOutputAnsiLines,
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

  it("renders unified light shell style with PID/ID copy and TUI-aligned shortcuts", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({ job_id: "job-shell-99", pid: 54321, status: "completed" }),
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    // 浅色暖白外壳（与应用 JobsPanel 列表卡同底色）+ PID / Job ID 标识
    expect(wrapper.get('[data-testid="job-detail-drawer"]').classes()).toContain("bg-[#fbf8f3]");
    expect(wrapper.get('[data-testid="job-detail-pid"]').text()).toContain("PID 54321");
    expect(wrapper.get('[data-testid="job-detail-id"]').text()).toContain("#job-shell-99");

    // 点击 PID 复制
    await wrapper.get('[data-testid="job-detail-pid"]').trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith("54321");

    // 快捷键 w 切换折行
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre-wrap");
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "w" }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre");

    // 快捷键 r 触发刷新
    const callsBefore = tauriMocks.mockSafeInvoke.mock.calls.length;
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "r" }));
    await flushPromises();
    expect(tauriMocks.mockSafeInvoke.mock.calls.length).toBeGreaterThan(callsBefore);

    wrapper.unmount();
  });

  it("guards shortcuts against inputs, modifiers, IME composing, repeat, text selection, and two-step kill", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    const onKill = vi.fn().mockResolvedValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue({
      job_id: "job-very-long-identifier-987654",
      status: "running",
      output: "hello terminal\n",
      cursor: 15,
      exit_code: null,
    });

    const longCommand = `${"echo step && ".repeat(15)}done`;
    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({
          job_id: "job-very-long-identifier-987654",
          command: longCommand,
          status: "running",
        }),
        onKill,
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    // 长 job_id 截断展示且点击复制完整 ID
    expect(wrapper.get('[data-testid="job-detail-id"]').text()).toBe("#job-very-lon…");
    await wrapper.get('[data-testid="job-detail-id"]').trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith("job-very-long-identifier-987654");
    writeText.mockClear();

    // 焦点在输入框时不拦截单键 w
    const input = document.createElement("input");
    document.body.appendChild(input);
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "w", bubbles: true }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre-wrap");
    input.remove();

    // Ctrl/Meta/Alt 组合键不拦截
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "w", ctrlKey: true }));
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "w", metaKey: true }));
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "c", ctrlKey: true }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre-wrap");
    expect(writeText).not.toHaveBeenCalled();

    // IME 组合态不关闭抽屉也不触发单键
    const composingEsc = new KeyboardEvent("keydown", { key: "Escape", isComposing: true });
    window.dispatchEvent(composingEsc);
    await nextTick();
    expect(wrapper.emitted("close")).toBeUndefined();

    // repeat 连发按键被忽略
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "w", repeat: true }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-output"]').classes()).toContain("whitespace-pre-wrap");

    // 划词选区非空时 c 不拦截；空选区时 c 复制输出
    const getSelSpy = vi.spyOn(window, "getSelection").mockReturnValue({
      toString: () => "selected text",
    } as unknown as Selection);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "c" }));
    await flushPromises();
    expect(writeText).not.toHaveBeenCalled();

    getSelSpy.mockReturnValue({ toString: () => "" } as unknown as Selection);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "c" }));
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith("hello terminal\n");

    // e 展开/收起长命令
    expect(wrapper.get('[data-testid="job-detail-command"]').classes()).toContain("line-clamp-2");
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "e" }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-command"]').classes()).toContain("whitespace-pre-wrap");

    // G 恢复自动跟随
    await new Promise((resolve) => setTimeout(resolve, 32));
    const pre = wrapper.get('[data-testid="job-detail-output"]').element as HTMLElement;
    Object.defineProperty(pre, "scrollHeight", { value: 1000, configurable: true });
    Object.defineProperty(pre, "clientHeight", { value: 200, configurable: true });
    Object.defineProperty(pre, "scrollTop", { value: 10, writable: true, configurable: true });
    await wrapper.get('[data-testid="job-detail-output"]').trigger("scroll");
    expect(wrapper.get('[data-testid="job-detail-follow-state"]').text()).toContain("已暂停跟随");
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "G" }));
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-follow-state"]').text()).toContain("自动跟随");

    // x 两段确认终止：首次进入待确认态且不调用 onKill；Esc 先取消确认不关抽屉
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "x" }));
    await nextTick();
    expect(onKill).not.toHaveBeenCalled();
    expect(wrapper.get('[data-testid="job-detail-kill-confirm-hint"]').text()).toContain("再次按 x 确认终止");
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await nextTick();
    expect(wrapper.emitted("close")).toBeUndefined();
    expect(wrapper.find('[data-testid="job-detail-kill-confirm-hint"]').exists()).toBe(false);

    // 连续两次 x 执行终止
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "x" }));
    await nextTick();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "x" }));
    await flushPromises();
    expect(onKill).toHaveBeenCalledWith("job-very-long-identifier-987654");

    // 剪贴板不可用降级错误展示
    Object.defineProperty(navigator, "clipboard", {
      value: undefined,
      configurable: true,
    });
    await wrapper.get('[data-testid="job-detail-copy-output"]').trigger("click");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-error"]').text()).toContain("不支持剪贴板写入");

    // 切任务后复位 actionError 与状态
    await wrapper.setProps({ job: makeJob({ job_id: "job-next", status: "completed" }) });
    await flushPromises();
    expect(wrapper.find('[data-testid="job-detail-error"]').exists()).toBe(false);

    wrapper.unmount();
  });

  it("renders safe SGR ANSI colors, in-log search highlight/navigation, and line number toggle", async () => {
    // 1) 白名单 SGR 解析单元测试（安全剥离 OSC/DCS/C1/Bidi，保留色彩类名）
    const parsed = parseJobOutputAnsiLines(
      "\x1b[1;32mPASS\x1b[0m \x1b[38;5;196mtext\x1b[0m\n\x1b]0;title\x07\x1b[2J\u202e\x1b[31mFAIL\x1b[0m\n"
    );
    expect(parsed).toHaveLength(2);
    expect(parsed[0][0]).toEqual({ text: "PASS", classes: "text-emerald-600 font-semibold" });
    expect(parsed[1][0]).toEqual({ text: "FAIL", classes: "text-rose-600" });

    // 2) 组件渲染：SGR 色彩、/ 搜索、匹配计数、Esc 优先关闭搜索、# 行号切换
    tauriMocks.mockSafeInvoke.mockResolvedValue({
      job_id: "job-p1",
      status: "completed",
      output: "\x1b[32mOK line\x1b[0m\n\x1b[31mError first\x1b[0m\nnormal\nerror second\n",
      cursor: 60,
      exit_code: 1,
    });

    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({ job_id: "job-p1", status: "completed" }),
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    // SGR 颜色 span 渲染且不含原始转义符
    const outputEl = wrapper.get('[data-testid="job-detail-output"]');
    expect(outputEl.html()).toContain("text-emerald-600");
    expect(outputEl.html()).toContain("text-rose-600");
    expect(outputEl.text()).toBe("OK line\nError first\nnormal\nerror second");

    // 按 / 打开搜索框
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "/" }));
    await nextTick();
    const searchInput = wrapper.get('[data-testid="job-detail-search-input"]');
    await searchInput.setValue("error");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-search-count"]').text()).toBe("1/2");
    expect(wrapper.findAll('[data-testid="job-detail-search-mark"]')).toHaveLength(2);

    // 点击下一个匹配 -> 2/2
    await wrapper.get('[data-testid="job-detail-search-next"]').trigger("click");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-search-count"]').text()).toBe("2/2");

    // Esc 优先关闭搜索而不关闭抽屉
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await nextTick();
    expect(wrapper.find('[data-testid="job-detail-search-bar"]').exists()).toBe(false);
    expect(wrapper.emitted("close")).toBeUndefined();

    // 按 # 切换行号列
    expect(wrapper.findAll('[data-testid="job-detail-line-num"]')).toHaveLength(0);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "#" }));
    await nextTick();
    expect(wrapper.findAll('[data-testid="job-detail-line-num"]')).toHaveLength(4);

    wrapper.unmount();
  });

  it("handles colon/malformed CSI-m without leaks, cross-SGR search, IME Enter guard, and Ctrl+F reset", async () => {
    // 1) 冒号参数与畸形 CSI-m 不得泄漏原始转义文本
    const weird = parseJobOutputAnsiLines(
      "\x1b[38:2:255:0:0mRED\x1b[4:3mWAVE\x1b[32?mBAD\x1b[32 mSPACE\n"
    );
    expect(weird).toHaveLength(1);
    expect(weird[0].map((s) => s.text).join("")).toBe("REDWAVEBADSPACE");

    // 2) 跨 SGR 色彩片段搜索 + 搜索框 IME Enter 防护 + Ctrl+F 与切任务复位
    tauriMocks.mockSafeInvoke.mockResolvedValue({
      job_id: "job-cross-sgr",
      status: "completed",
      output: "\x1b[31mError\x1b[0m: timeout\n\x1b[31merror\x1b[0m: timeout again\n",
      cursor: 50,
      exit_code: 1,
    });

    const wrapper = mount(JobDetailDrawer, {
      props: {
        sessionId: "session-1",
        job: makeJob({ job_id: "job-cross-sgr", status: "completed" }),
      },
      global: {
        stubs: { teleport: true },
      },
    });
    await flushPromises();

    // Ctrl+F 打开搜索框
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "f", ctrlKey: true }));
    await nextTick();
    const searchInput = wrapper.get('[data-testid="job-detail-search-input"]');
    await searchInput.setValue("error: timeout");
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-search-count"]').text()).toBe("1/2");

    // IME 组合态按 Enter 不应跳转到 2/2
    await searchInput.trigger("keydown", { key: "Enter", isComposing: true });
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-search-count"]').text()).toBe("1/2");

    // 正常按 Enter 跳转到 2/2
    await searchInput.trigger("keydown", { key: "Enter", isComposing: false });
    await nextTick();
    expect(wrapper.get('[data-testid="job-detail-search-count"]').text()).toBe("2/2");

    // 切换任务自动关闭并清空搜索栏
    await wrapper.setProps({ job: makeJob({ job_id: "job-other", status: "completed" }) });
    await flushPromises();
    expect(wrapper.find('[data-testid="job-detail-search-bar"]').exists()).toBe(false);

    wrapper.unmount();
  });
});

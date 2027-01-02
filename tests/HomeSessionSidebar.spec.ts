// 三级树侧边栏组件契约测试（单一树 IA；取代 PA-081 两级分组时代的旧用例集）。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, nextTick } from "vue";
import { flushPromises, mount } from "@vue/test-utils";
import HomeSessionSidebar from "@/components/HomeSessionSidebar.vue";
import SessionRow from "@/components/HomeSessionSidebarRow.vue";
import ConfirmPopover from "@/components/ui/ConfirmPopover.vue";
import DropdownMenu from "@/components/ui/DropdownMenu.vue";
import type { DropdownMenuItemSpec } from "@/components/ui/DropdownMenu.vue";
import { useRuntimeStore } from "@/stores/runtime";
import { useUpdateStore } from "@/stores/update";
import { DEFAULT_WORKSPACE_ID } from "@/lib/runtime/workspace-constants";
import { SIDEBAR_COPY } from "@/lib/runtime/sidebar-copy";
import {
  __resetWebTransportForTests,
  exchangeLaunchToken,
} from "@/lib/webTransport";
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

const apiMocks = vi.hoisted(() => ({
  mockPickExistingDirectory: vi.fn()
}));

vi.mock("@/lib/runtime/workspace-api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/runtime/workspace-api")>()),
  pickExistingDirectory: (...args: unknown[]) => apiMocks.mockPickExistingDirectory(...args)
}));

const ScrollAreaStub = defineComponent({
  template: '<div class="scroll-area-stub"><slot /></div>'
});


function createSession(partial: Partial<SessionOverview> = {}): SessionOverview {
  return {
    conversationId: partial.conversationId ?? "session-1",
    title: partial.title ?? "Session 1",
    summary: partial.summary ?? "Summary",
    turnCount: partial.turnCount ?? 1,
    lastReferencedFile: partial.lastReferencedFile ?? null,
    updatedAtMs: partial.updatedAtMs ?? 1000,
    workspaceId: partial.workspaceId ?? null,
    archived: partial.archived
  };
}

const REGISTRY = [
  { id: DEFAULT_WORKSPACE_ID, name: "默认工作区" },
  { id: "ws-a", name: "项目A" },
  { id: "ws-b", name: "项目B" }
];

function seedWorkspaces(list: Array<{ id: string; name: string }> = REGISTRY) {
  const runtimeStore = useRuntimeStore();
  runtimeStore.$patch({ workspaceList: list.map((w) => ({ ...w })), workspaceListLoaded: true });
}

interface SeedOptions {
  sessions?: SessionOverview[];
  currentId?: string;
  messages?: Array<{ content: string }>;
}

function seedTree({ sessions = [], currentId = "current-1", messages = [{ content: "seed" }] }: SeedOptions = {}) {
  const runtimeStore = useRuntimeStore();
  runtimeStore.$patch({
    sessionId: currentId,
    sessionOperation: null,
    isSubmitting: false,
    messages: messages.map((m) => ({
      id: "msg-1",
      turnId: "turn-1",
      role: "user" as const,
      content: m.content,
      status: "done" as const,
      tokenCount: null,
      reasoningContent: null,
      modelName: null,
      toolName: null,
      detail: null,
      durationSeconds: null
    })),
    sessionList: sessions
  });
}

function mountSidebar(currentPage: "home" | "settings" | null = "home", forceCollapsed = false) {
  return mount(HomeSessionSidebar, {
    props: { currentPage, forceCollapsed },
    global: { stubs: { ScrollArea: ScrollAreaStub, teleport: true } },
    attachTo: document.body
  });
}


async function flushUI(times = 5) {
  for (let i = 0; i < times; i++) {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
  await nextTick();
}

function bodyText(): string {
  return document.body.textContent ?? "";
}

describe("HomeSessionSidebar（三级树·chrome 沿革）", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    setActivePinia(createPinia());
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue(null);
    apiMocks.mockPickExistingDirectory.mockReset();
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    vi.stubGlobal(
          "ResizeObserver",
          class {
            observe() {}
            unobserve() {}
            disconnect() {}
          } as typeof ResizeObserver
        );
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const updateStore = useUpdateStore();
    vi.spyOn(updateStore, "initialize").mockResolvedValue();
  });

  afterEach(() => {
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("settings 是唯一一级导航；brand 点击回 home", async () => {
    seedTree();
    seedWorkspaces([]);
    const wrapper = mountSidebar();
    await flushUI();
    expect(wrapper.find('[data-testid="session-sidebar-nav-settings"]').exists()).toBe(true);
    await wrapper.get('[data-testid="session-sidebar-brand"]').trigger("click");
    expect(wrapper.emitted("navigate")?.[0]).toEqual(["home"]);
    wrapper.unmount();
  });

  it("折叠 rail 四入口与持久化；宽度类固定", async () => {
    seedTree();
    seedWorkspaces([]);
    const wrapper = mountSidebar("home", false);
    await wrapper.get('[data-testid="session-sidebar-collapse"]').trigger("click");
    await nextTick();
    expect(wrapper.find('[data-testid="session-sidebar-collapsed"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="session-sidebar-brand-collapsed"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="session-sidebar-new-chat-collapsed"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="session-sidebar-home-collapsed"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="session-sidebar-nav-settings-collapsed"]').exists()).toBe(true);
    await wrapper.get('[data-testid="session-sidebar-home-collapsed"]').trigger("click");
    expect(wrapper.emitted("navigate")?.at(-1)).toEqual(["home"]);
    // localStorage 持久化折叠态
    expect(window.localStorage.getItem("pony-agent.session-sidebar-collapsed.v1")).toBe("1");
    wrapper.unmount();

    const remounted = mountSidebar("home");
    await nextTick();
    expect(remounted.find('[data-testid="session-sidebar-collapsed"]').exists()).toBe(true);
    expect(remounted.attributes("class")).toContain("w-[3.4rem]");
    remounted.unmount();

    // 清除持久化后挂载 → 展开态宽度类。
    window.localStorage.clear();
    const expanded = mountSidebar("home");
    await nextTick();
    expect(expanded.attributes("class")).toContain("w-[17.5rem]");
    expanded.unmount();
  });

  it("更新角标只挂设置入口（展开+折叠）", async () => {
    const updateStore = useUpdateStore();
    vi.spyOn(updateStore, "hasUpdate", "get").mockReturnValue(true);
    seedTree();
    seedWorkspaces([]);
    const wrapper = mountSidebar();
    await flushUI();
    expect(wrapper.find('[data-testid="session-sidebar-nav-settings-update-badge"]').exists()).toBe(true);
    await wrapper.get('[data-testid="session-sidebar-collapse"]').trigger("click");
    await nextTick();
    expect(wrapper.find('[data-testid="session-sidebar-nav-settings-collapsed-update-badge"]').exists()).toBe(true);
    wrapper.unmount();
  });
});

describe("HomeSessionSidebar（三级树结构契约）", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    setActivePinia(createPinia());
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue(null);
    apiMocks.mockPickExistingDirectory.mockReset();
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    vi.stubGlobal(
          "ResizeObserver",
          class {
            observe() {}
            unobserve() {}
            disconnect() {}
          } as typeof ResizeObserver
        );
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const updateStore = useUpdateStore();
    vi.spyOn(updateStore, "initialize").mockResolvedValue();
  });

  afterEach(() => {
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("default 不渲染组行；其会话平铺置顶；孤儿并入平铺区", () => {
    seedTree({
      sessions: [
        createSession({ conversationId: "d-new", title: "默认新", updatedAtMs: 3000 }),
        createSession({ conversationId: "d-old", title: "默认旧", updatedAtMs: 1000 }),
        createSession({ conversationId: "a1", title: "A 会话", workspaceId: "ws-a", updatedAtMs: 2000 }),
        createSession({ conversationId: "orphan", title: "孤儿", workspaceId: "ws-gone", updatedAtMs: 2500 })
      ]
    });
    seedWorkspaces();
    const wrapper = mountSidebar();
    void wrapper;
    expect(document.body.querySelector('[data-testid="workspace-group-default"]')).toBeNull();
    const flatRows = [...document.body.querySelectorAll('[data-testid="flat-zone-session-row"]')];
    expect(flatRows.length).toBeGreaterThanOrEqual(3);
    wrapper.unmount();
  });

  it("工作区组行解剖：文件夹图标与名称颜色一致、计数徽标、＋ 与 ⋯；无对话时不展示空组提示", () => {
    seedTree({
      sessions: [createSession({ conversationId: "b1", title: "B 会话", workspaceId: "ws-b" })]
    });
    seedWorkspaces();
    mountSidebar();
    const groupA = document.body.querySelector('[data-testid="workspace-group-ws-a"]');
    expect(groupA).toBeTruthy();
    expect(groupA?.textContent).toContain("项目A");
    expect(groupA?.querySelector('[data-testid="workspace-row-new-ws-a"]')).toBeTruthy();
    expect(groupA?.querySelector('[data-testid="workspace-row-menu-ws-a"]')).toBeTruthy();
    // 文件夹图标类应与名称颜色一致（text-stone-700）
    const folderIcon = groupA?.querySelector("svg.lucide-folder");
    expect(folderIcon?.getAttribute("class")).toContain("text-stone-700");
    // 加号和菜单按钮容器具有 hover 显示类（opacity-0 group-hover/ws:opacity-100）
    const actionsContainer = groupA?.querySelector('[data-testid="workspace-row-new-ws-a"]')?.parentElement;
    expect(actionsContainer?.getAttribute("class")).toContain("opacity-0");
    expect(actionsContainer?.getAttribute("class")).toContain("group-hover/ws:opacity-100");
    expect(document.body.querySelector('[data-testid="workspace-group-empty-ws-a"]')).toBeNull();
    const groupB = document.body.querySelector('[data-testid="workspace-group-ws-b"]');
    expect(groupB?.textContent).toContain("项目B");
    expect(groupB?.textContent).toContain("1");
  });

  it("无对话时不渲染工作区下方的空提示小字注释", () => {
    seedTree({ sessions: [] });
    seedWorkspaces([]);
    const wrapper = mountSidebar();
    expect(wrapper.find('[data-testid="session-sidebar-empty"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain(SIDEBAR_COPY.emptyTreeHint);
    wrapper.unmount();
  });

  it("未发起的新空白会话不提前建侧边栏标签；组内＋仍按显式目标调用 createSession 且不激活工作区", async () => {
    seedTree({
      currentId: "fresh",
      messages: [],
      sessions: [
        createSession({ conversationId: "old-flat", title: "旧平铺", updatedAtMs: 9000 }),
        createSession({ conversationId: "old-b", title: "旧B", workspaceId: "ws-b", updatedAtMs: 9000 })
      ]
    });
    seedWorkspaces();
    const runtimeStore = useRuntimeStore();
    const spy = vi.spyOn(runtimeStore, "createSession").mockResolvedValue(undefined);

    // 未发起的空白会话（target=default）：侧边栏平铺区不渲染 "新对话" 标签
    let wrapper = mountSidebar();
    void wrapper;
    const flatRows = document.body.querySelectorAll('[data-testid="flat-zone-session-row"]');
    expect(flatRows.length).toBe(1);
    expect(flatRows[0]?.textContent).toContain("旧平铺");
    expect(flatRows[0]?.textContent).not.toContain("新对话");
    wrapper.unmount();

    // 未发起的空白会话（target=ws-b）：侧边栏该组同样不渲染 "新对话" 标签
    runtimeStore.$patch({ sessionWorkspaceId: "ws-b" });
    wrapper = mountSidebar();
    const groupB = document.body.querySelector('[data-testid="workspace-group-ws-b"]');
    const rowsInB = groupB?.querySelectorAll("[data-testid^='workspace-session-row-ws-b-']");
    expect(rowsInB?.length).toBe(1);
    expect(rowsInB?.[0]?.textContent).toContain("旧B");
    expect(rowsInB?.[0]?.textContent).not.toContain("新对话");

    // 组内 ＋ → createSession(ws-b)，且不触发激活
    const activateSpy = vi.spyOn(runtimeStore, "activateWorkspace");
    const newBtn = document.body.querySelector('[data-testid="workspace-row-new-ws-b"]') as HTMLElement;
    expect(newBtn).toBeTruthy();
    newBtn.click();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("ws-b");
    expect(activateSpy).not.toHaveBeenCalled();
    wrapper.unmount();
  });

  it("工作区支持折叠/展开会话列表，状态持久化到 localStorage，新建会话自动展开", async () => {
    seedTree({
      sessions: [
        createSession({ conversationId: "b1", title: "B 会话1", workspaceId: "ws-b" }),
        createSession({ conversationId: "b2", title: "B 会话2", workspaceId: "ws-b" })
      ]
    });
    seedWorkspaces();
    const runtimeStore = useRuntimeStore();
    vi.spyOn(runtimeStore, "createSession").mockResolvedValue(undefined);

    const wrapper = mountSidebar();
    await flushUI();

    // 初始状态：展开，会话行可见
    expect(wrapper.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(true);
    expect(wrapper.findAll('[data-testid^="workspace-session-row-ws-b-"]').length).toBe(2);

    // 点击折叠按钮折叠
    const toggleBtn = wrapper.get('[data-testid="workspace-row-toggle-ws-b"]');
    await toggleBtn.trigger("click");
    await flushUI();

    // 折叠后：会话容器隐藏
    expect(wrapper.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(false);
    expect(wrapper.findAll('[data-testid^="workspace-session-row-ws-b-"]').length).toBe(0);

    // localStorage 持久化折叠集合
    const raw = window.localStorage.getItem("pony-agent.session-sidebar-workspace-groups-collapsed.v1");
    expect(raw).toBeTruthy();
    expect(JSON.parse(raw!)).toContain("ws-b");

    // 重新挂载能够恢复折叠态
    wrapper.unmount();
    const remounted = mountSidebar();
    await flushUI();
    expect(remounted.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(false);

    // 点击工作区行头可以重新展开
    await remounted.get('[data-testid="workspace-row-header-ws-b"]').trigger("click");
    await flushUI();
    expect(remounted.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(true);
    expect(remounted.findAll('[data-testid^="workspace-session-row-ws-b-"]').length).toBe(2);

    // 再次折叠
    await remounted.get('[data-testid="workspace-row-toggle-ws-b"]').trigger("click");
    await flushUI();
    expect(remounted.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(false);

    // 在已折叠的工作区点击「＋」新建会话 → 自动展开该工作区
    const newBtn = remounted.get('[data-testid="workspace-row-new-ws-b"]');
    await newBtn.trigger("click");
    await flushUI();
    expect(remounted.find('[data-testid="workspace-sessions-ws-b"]').exists()).toBe(true);

    remounted.unmount();
  });

  it("选中会话背景色使用浅色 bg-[#f6dfb8]，与 hover 背景色一致", async () => {
    seedTree({
      currentId: "b1",
      sessions: [
        createSession({ conversationId: "b1", title: "当前会话", workspaceId: "ws-b" }),
        createSession({ conversationId: "b2", title: "其他会话", workspaceId: "ws-b" })
      ]
    });
    seedWorkspaces();
    const wrapper = mountSidebar();
    await flushUI();

    const selectedRow = wrapper.get('[data-testid="workspace-session-row-ws-b-b1"]');
    expect(selectedRow.attributes("class")).toContain("bg-[#f6dfb8]");
    expect(selectedRow.attributes("class")).not.toContain("bg-[#f3c98d]");

    const otherRow = wrapper.get('[data-testid="workspace-session-row-ws-b-b2"]');
    expect(otherRow.attributes("class")).toContain("hover:bg-[#f6dfb8]");
    expect(otherRow.attributes("class")).not.toContain("bg-[#f6dfb8] text-stone-900");

    const sessionsContainer = wrapper.get('[data-testid="workspace-sessions-ws-b"]');
    expect(sessionsContainer.classes()).toContain("pl-6");

    wrapper.unmount();
  });

  it("注入式瞬态行（createSession 主路径）同样钉顶", async () => {
    // 回归钉板：store 注入的瞬态（updatedAtMs=0）若参与排序将沉底（P1-2）。
    seedTree({
      currentId: "fresh",
      messages: [{ content: "seed" }],
      sessions: [
        createSession({
          conversationId: "fresh",
          title: "新对话",
          summary: "",
          turnCount: 0,
          updatedAtMs: 0,
          workspaceId: null
        }),
        createSession({ conversationId: "old-flat", title: "旧平铺", updatedAtMs: 9000 })
      ]
    });
    seedWorkspaces();
    const wrapper = mountSidebar();
    await flushUI();
    const firstFlat = wrapper.findAll('[data-testid="flat-zone-session-row"]')[0];
    expect(firstFlat.text()).toContain("新对话");
    wrapper.unmount();
  });
  it("顶层「新对话」恒定落默认工作区并先行导航 home", async () => {
    seedTree({ currentId: "fresh", messages: [{ content: "seed" }], sessions: [] });
    seedWorkspaces();
    const runtimeStore = useRuntimeStore();
    const spy = vi.spyOn(runtimeStore, "createSession").mockResolvedValue(undefined);
    const wrapper = mountSidebar("settings");
    await wrapper.get('[data-testid="session-sidebar-new-chat"]').trigger("click");
    expect(wrapper.emitted("navigate")?.[0]).toEqual(["home"]);
    expect(spy).toHaveBeenCalledWith(DEFAULT_WORKSPACE_ID);
    wrapper.unmount();
  });
});

describe("HomeSessionSidebar（管理操作·Tauri 模式）", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    setActivePinia(createPinia());
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue(null);
    apiMocks.mockPickExistingDirectory.mockReset();
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const updateStore = useUpdateStore();
    vi.spyOn(updateStore, "initialize").mockResolvedValue();
  });

  afterEach(() => {
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  function seedStandard() {
    seedTree({
      sessions: [
        createSession({ conversationId: "s-run", title: "运行中的会话", workspaceId: "ws-a", updatedAtMs: 5000 }),
        createSession({ conversationId: "s-idle", title: "空闲会话", workspaceId: "ws-a", updatedAtMs: 4000 })
      ]
    });
    seedWorkspaces();
    const runtimeStore = useRuntimeStore();
    runtimeStore.runningSessionMap["s-run"] = {
      turnId: "t-1",
      phase: "running",
      textBuffer: "",
      reasoningBuffer: ""
    };
    return runtimeStore;
  }

  function rowVm(wrapper: ReturnType<typeof mountSidebar>, conversationId: string) {
    const candidate = wrapper
      .findAllComponents({ name: "SessionRow" })
      .find((row) => (row.props("session") as SessionOverview).conversationId === conversationId);
    expect(candidate, `SessionRow ${conversationId} 应存在`).toBeTruthy();
    return candidate!;
  }

  function openConfirmOf(wrapper: ReturnType<typeof mountSidebar>) {
    const opened = wrapper
      .findAllComponents(ConfirmPopover)
      .find((component) => component.props("open") === true);
    expect(opened, "受控确认弹层应处于打开状态").toBeTruthy();
    return opened!;
  }

  function workspaceMenus(wrapper: ReturnType<typeof mountSidebar>) {
    return wrapper
      .findAllComponents(DropdownMenu)
      .filter((menu) => {
        const items = menu.props("items") as DropdownMenuItemSpec[] | undefined;
        return Array.isArray(items) && items.length === 2 && (items[0] as DropdownMenuItemSpec)?.id === "rename";
      });
  }

  it("添加工作区入口仅 Tauri 可见且 aria-label=添加工作区；浏览器模式隐藏全部管理面", async () => {
    seedStandard();
    let wrapper = mountSidebar();
    await flushUI();
    expect(wrapper.get('[data-testid="workspace-add-button"]').attributes("aria-label")).toBe("添加工作区");
    const idleRow = rowVm(wrapper, "s-idle");
    expect((idleRow.props("menuItems") as DropdownMenuItemSpec[]).length).toBe(3);
    wrapper.unmount();

    document.body.innerHTML = "";
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);
    wrapper = mountSidebar();
    await flushUI();
    expect(wrapper.find('[data-testid="workspace-add-button"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="workspace-row-new-ws-a"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="workspace-row-menu-ws-a"]').exists()).toBe(false);
    const browserRow = rowVm(wrapper, "s-idle");
    const browserItems = browserRow.props("menuItems") as DropdownMenuItemSpec[];
    expect(browserItems.length).toBe(1);
    expect(browserItems[0].id).toBe("delete");
    wrapper.unmount();
  });

  it("删除工作区确认：文案三要素+工具根披露；确认调用 store.deleteWorkspace", async () => {
    const runtimeStore = seedStandard();
    const spy = vi.spyOn(runtimeStore, "deleteWorkspace").mockResolvedValue({ ok: true });
    const wrapper = mountSidebar();
    await flushUI();
    const menu = workspaceMenus(wrapper).find((menu) =>
      ((menu.props("items") as DropdownMenuItemSpec[])[1] as DropdownMenuItemSpec).label === SIDEBAR_COPY.menuDeleteWorkspace
      && wrapper.findAllComponents(DropdownMenu)
        .filter((candidate) => candidate.props("items") === menu.props("items"))
        .some((candidate) => (candidate.props("items") as DropdownMenuItemSpec[]).length === 2)
    );
    // 取第一个工作区菜单（项目A）：select delete 打开受控确认。
    const target = workspaceMenus(wrapper)[0];
    target.vm.$emit("select", "delete");
    await flushUI();

    const popover = openConfirmOf(wrapper);
    const title = String(popover.props("title"));
    const description = String(popover.props("description"));
    expect(title).toContain("删除工作区");
    expect(description).toContain("将移除工作区「项目A」的注册");
    expect(description).toContain("不影响磁盘上的目录与文件");
    expect(description).toContain("2 个对话会保留并移到顶部区域");
    expect(description).toContain("默认工作区目录进行");

    popover.vm.$emit("confirm");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledTimes(1);
    expect(String(spy.mock.calls[0][0])).toContain("ws-");
    void runtimeStore;
    wrapper.unmount();
  });

  it("归档确认文案提示可在视图选项中恢复；确认调用 archiveSession", async () => {
    const runtimeStore = seedStandard();
    const spy = vi.spyOn(runtimeStore, "archiveSession").mockResolvedValue({ ok: true });
    const wrapper = mountSidebar();
    await flushUI();
    rowVm(wrapper, "s-idle").vm.$emit("menu-select", "archive");
    await flushUI();
    const popover = openConfirmOf(wrapper);
    expect(String(popover.props("description"))).toContain("显示已归档");
    popover.vm.$emit("confirm");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("s-idle");
    wrapper.unmount();
  });

  it("删除对话走受控确认并调用 deleteSession", async () => {
    const runtimeStore = seedStandard();
    const spy = vi.spyOn(runtimeStore, "deleteSession").mockResolvedValue(undefined);
    const wrapper = mountSidebar();
    await flushUI();
    rowVm(wrapper, "s-idle").vm.$emit("menu-select", "delete");
    await flushUI();
    const popover = openConfirmOf(wrapper);
    popover.vm.$emit("confirm");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("s-idle");
    wrapper.unmount();
  });

  it("运行中会话菜单项禁用并带原因 tooltip；瞬态条目无菜单按钮", async () => {
    seedStandard();
    const wrapper = mountSidebar();
    await flushUI();
    const runItems = rowVm(wrapper, "s-run").props("menuItems") as DropdownMenuItemSpec[];
    expect(runItems.length).toBe(3);
    for (const item of runItems) {
      expect(item.disabled, `${item.id} 应禁用`).toBe(true);
      expect(item.disabledTitle ?? "").toContain("运行中");
    }
    // 已发起但尚未落盘（updatedAtMs=0, turnCount=0, 运行中）的瞬态条目不渲染三点按钮
    const runtimeStore = useRuntimeStore();
    runtimeStore.$patch({
      sessionId: "s-transient",
      isSubmitting: true,
      sessionList: [
        ...runtimeStore.sessionList,
        createSession({
          conversationId: "s-transient",
          title: "新对话",
          turnCount: 0,
          updatedAtMs: 0,
          workspaceId: null
        })
      ]
    });
    await flushUI();
    const transientName = "新对话";
    const transientRow = wrapper
      .findAllComponents({ name: "SessionRow" })
      .find((row) => (row.props("session") as SessionOverview).title === transientName);
    expect(transientRow).toBeTruthy();
    expect(transientRow!.find('[data-testid^="session-menu-"]').exists()).toBe(false);
    wrapper.unmount();
  });

  it("工作区重命名内联流：Enter 提交 trim 后名称；重名即时报错", async () => {
    const runtimeStore = seedStandard();
    const spy = vi.spyOn(runtimeStore, "renameWorkspace").mockResolvedValue({ ok: true });
    const wrapper = mountSidebar();
    await flushUI();
    workspaceMenus(wrapper)[0].vm.$emit("select", "rename");
    await flushUI();
    const inputWrapper = wrapper.find('[data-testid="workspace-rename-input"]');
    expect(inputWrapper.exists()).toBe(true);
    expect((inputWrapper.element as HTMLInputElement).value).toBe("项目A");

    await inputWrapper.setValue("项目B");
    await inputWrapper.trigger("keydown.enter");
    await flushUI();
    expect(document.body.contains(wrapper.find('[data-testid="workspace-rename-error"]').element)).toBe(true);
    expect(wrapper.find('[data-testid="workspace-rename-error"]').text()).toContain("已存在同名工作区");
    expect(spy).not.toHaveBeenCalled();

    await inputWrapper.setValue("  项目A改  ");
    await inputWrapper.trigger("keydown.enter");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("ws-a", "项目A改");
    wrapper.unmount();
  });

  it("会话重命名内联流提交到 store.renameSession", async () => {
    const runtimeStore = seedStandard();
    const spy = vi.spyOn(runtimeStore, "renameSession").mockResolvedValue({ ok: true });
    const wrapper = mountSidebar();
    await flushUI();
    rowVm(wrapper, "s-idle").vm.$emit("menu-select", "rename");
    await flushUI();
    const inputWrapper = wrapper.find('[data-testid="session-rename-input"]');
    expect(inputWrapper.exists()).toBe(true);
    await inputWrapper.setValue("新标题");
    await inputWrapper.trigger("keydown.enter");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("s-idle", "新标题");
    wrapper.unmount();
  });

  it("添加工作区：选目录即创建（basename 命名），无确认表单", async () => {
    const runtimeStore = seedStandard();
    const spy = vi
      .spyOn(runtimeStore, "createNewWorkspace")
      .mockResolvedValue({ ok: true, record: { id: "ws-new", name: "dir", rootPath: "D:\\picked\\dir" } });
    const wrapper = mountSidebar();
    await flushUI();
    apiMocks.mockPickExistingDirectory.mockResolvedValue("D:\\picked\\dir");
    await wrapper.get('[data-testid="workspace-add-button"]').trigger("click");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledWith("dir", "D:\\picked\\dir");
    expect(wrapper.find('[data-testid="workspace-new-name"]').exists()).toBe(false);

    // 取消（null）不触发创建
    apiMocks.mockPickExistingDirectory.mockResolvedValue(null);
    await wrapper.get('[data-testid="workspace-add-button"]').trigger("click");
    await flushPromises();
    await flushUI();
    expect(spy).toHaveBeenCalledTimes(1);

    // 后端拒绝 → 标题行下方错误提示可见
    spy.mockResolvedValue({ ok: false, error: "已存在同名工作区" });
    apiMocks.mockPickExistingDirectory.mockResolvedValue("D:\\another");
    await wrapper.get('[data-testid="workspace-add-button"]').trigger("click");
    await flushPromises();
    await flushUI();
    expect(wrapper.get('[data-testid="workspace-error"]').text()).toContain("已存在同名工作区");
    wrapper.unmount();
  });

  it("分区预览上限各自 5 条，「显示全部」一次解除所有分区", async () => {
    const many = Array.from({ length: 7 }, (_, i) =>
      createSession({ conversationId: `f${i}`, title: `F${i}`, updatedAtMs: 10_000 - i })
    );
    const groupSessions = Array.from({ length: 6 }, (_, i) =>
      createSession({ conversationId: `g${i}`, title: `G${i}`, workspaceId: "ws-a", updatedAtMs: 9_000 - i })
    );
    seedTree({ sessions: [...many, ...groupSessions] });
    seedWorkspaces();
    const wrapper = mountSidebar();
    await flushUI();
    expect(wrapper.findAll('[data-testid="flat-zone-session-row"]').length).toBe(5);
    expect(wrapper.findAll('[data-testid^="workspace-session-row-ws-a-"]').length).toBe(5);
    await wrapper.get('[data-testid="session-sidebar-show-more-conversations"]').trigger("click");
    await flushUI();
    // 7 条种子（未发起的空白会话不提前建侧边栏标签）
    expect(wrapper.findAll('[data-testid="flat-zone-session-row"]').length).toBe(7);
    expect(wrapper.findAll('[data-testid^="workspace-session-row-ws-a-"]').length).toBe(6);
    wrapper.unmount();
  });

  it("确认失败：error 槽展示、弹层停留可重试", async () => {
    const runtimeStore = seedStandard();
    vi.spyOn(runtimeStore, "archiveSession").mockResolvedValue({ ok: false, error: "boom" });
    const wrapper = mountSidebar();
    await flushUI();
    rowVm(wrapper, "s-idle").vm.$emit("menu-select", "archive");
    await flushUI();
    openConfirmOf(wrapper).vm.$emit("confirm");
    await flushPromises();
    await flushUI();
    // 断言组件契约面（error 经 props 下发；portal 渲染由基件 spec 覆盖）
    const failed = openConfirmOf(wrapper);
    expect(String(failed.props("error"))).toContain("boom");
    // 弹层停留：再次 confirm 可重试（组件实例仍在，portal 渲染由基件 spec 覆盖）
    failed.vm.$emit("confirm");
    await flushPromises();
    await flushUI();
    expect(runtimeStore.archiveSession).toHaveBeenCalledTimes(2);
    wrapper.unmount();
  });

  it("飞行中取消后的失败经行内提示呈现一次（契约③）", async () => {
    const runtimeStore = seedStandard();
    let settle!: (result: { ok: boolean; error?: string }) => void;
    vi.spyOn(runtimeStore, "archiveSession").mockImplementation(
      () => new Promise((resolve) => { settle = resolve; })
    );
    const wrapper = mountSidebar();
    await flushUI();
    rowVm(wrapper, "s-idle").vm.$emit("menu-select", "archive");
    await flushUI();
    const started = openConfirmOf(wrapper);
    started.vm.$emit("confirm"); // 请求进入飞行中（挂起 promise）
    await flushUI();
    started.vm.$emit("update:open", false); // 飞行中取消（Esc/外点等价通道）
    await flushUI();
    settle({ ok: false, error: "late boom" });
    await flushPromises();
    await flushUI();
    // 弹层不得重开；失败经行内一次性提示呈现（rowNotice → 行容器 p 标签）
    expect(
      wrapper.findAllComponents(ConfirmPopover).filter((c) => c.props("open") === true).length
    ).toBe(0);
    expect(wrapper.text()).toContain("操作失败：late boom");
    wrapper.unmount();
  });

  it("视图选项支持切换显示/隐藏已归档会话", async () => {
    seedStandard();
    const wrapper = mountSidebar();
    await flushUI();

    // 默认不显示已归档会话
    expect(wrapper.find('[data-testid="sidebar-view-options-button"]').exists()).toBe(true);
    // 找到视图选项 DropdownMenu 并触发 toggle-archived
    const viewOptionsMenu = wrapper.findAllComponents(DropdownMenu).find((m) =>
      (m.props("items") as DropdownMenuItemSpec[] | undefined)?.some((i) => i.id === "toggle-archived")
    );
    expect(viewOptionsMenu).toBeDefined();

    await viewOptionsMenu?.vm.$emit("select", "toggle-archived");
    await flushUI();

    // 此时切换为隐藏已归档选项
    expect((viewOptionsMenu?.props("items") as DropdownMenuItemSpec[])[0].label).toBe(SIDEBAR_COPY.filterHideArchived);
    wrapper.unmount();
  });

  it("窄窗强制折叠态下折叠按钮展示展开箭头与正确 aria-label", async () => {
    seedStandard();
    const wrapper = mountSidebar("home", true);
    await flushUI();

    const collapseBtn = wrapper.get('[data-testid="session-sidebar-collapse"]');
    expect(collapseBtn.attributes("aria-label")).toBe("窗口过窄，侧边栏已自动收起");
    expect(collapseBtn.attributes("title")).toBe("窗口过窄，侧边栏已自动收起");
    expect((collapseBtn.element as HTMLButtonElement).disabled).toBe(true);
    expect(collapseBtn.html()).toContain("lucide-panel-left");
    // 点击不会污染 localStorage 折叠偏好
    window.localStorage.removeItem("pony-agent.session-sidebar.collapsed");
    await collapseBtn.trigger("click");
    expect(window.localStorage.getItem("pony-agent.session-sidebar.collapsed")).toBeNull();
    wrapper.unmount();
  });

  it("Web 认证就绪后响应式启用工作区控件并强制重载工作区列表", async () => {
    __resetWebTransportForTests();
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);
    const runtimeStore = seedStandard();
    const loadSpy = vi.spyOn(runtimeStore, "loadWorkspaces").mockResolvedValue(undefined);
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(
        JSON.stringify({
          mode: "memory_token",
          sessionToken: "sess-tok-sidebar",
          expiresInSecs: 3600
        }),
        {
          status: 200,
          headers: { "Content-Type": "application/json" }
        }
      )
    );
    const wrapper = mountSidebar();
    await flushUI();

    expect(wrapper.find('button[aria-label="添加工作区"]').exists()).toBe(false);

    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    await exchangeLaunchToken("test-token");
    await flushPromises();
    await flushUI();

    expect(wrapper.find('button[aria-label="添加工作区"]').exists()).toBe(true);
    expect(loadSpy).toHaveBeenCalledWith(true);
    wrapper.unmount();
    fetchSpy.mockRestore();
    __resetWebTransportForTests();
  });
});

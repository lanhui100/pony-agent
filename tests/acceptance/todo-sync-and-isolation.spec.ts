import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

const { mockSafeInvoke, mockIsTauriAvailable } = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockIsTauriAvailable: vi.fn(() => true),
}));

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: mockIsTauriAvailable,
  safeInvoke: mockSafeInvoke,
}));

import { TODO_CHANGED_EVENT, usePlanStore } from "@/stores/plan";

type TodoListArg = Parameters<
  ReturnType<typeof usePlanStore>["applyTodoChangedEvent"]
>[1];

function createTodoItems(
  items: Array<{
    content: string;
    status: "pending" | "in_progress" | "completed";
  }>,
): TodoListArg {
  return items as unknown as TodoListArg;
}

describe("plan store: todo sync and session isolation", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    mockSafeInvoke.mockReset();
    mockIsTauriAvailable.mockReturnValue(true);
  });

  it("1. 导出 TODO_CHANGED_EVENT 常量且值为 'todo://changed'", () => {
    expect(TODO_CHANGED_EVENT).toBe("todo://changed");
  });

  it("2. listTodos('') 与 listTodos('   ') 会立刻清空已有 todos 和 todosSessionId 且不发起 IPC", async () => {
    const store = usePlanStore();
    const initialTodos = createTodoItems([
      { content: "旧会话任务", status: "in_progress" },
    ]);

    mockSafeInvoke.mockResolvedValueOnce(initialTodos);
    await store.listTodos("session-old");

    expect(store.todosSessionId).toBe("session-old");
    expect(store.todos).toEqual(initialTodos);

    mockSafeInvoke.mockClear();

    const emptyResult = await store.listTodos("");
    expect(emptyResult).toEqual([]);
    expect(store.todos).toEqual([]);
    expect(store.todosSessionId).toBe("");
    expect(mockSafeInvoke).not.toHaveBeenCalled();

    // 重新灌入一次后验证纯空白字符串同样清空且不调用 IPC
    mockSafeInvoke.mockResolvedValueOnce(initialTodos);
    await store.listTodos("  session-trim  ");
    expect(store.todosSessionId).toBe("session-trim");
    expect(store.todos).toHaveLength(1);

    mockSafeInvoke.mockClear();

    const whitespaceResult = await store.listTodos("   ");
    expect(whitespaceResult).toEqual([]);
    expect(store.todos).toEqual([]);
    expect(store.todosSessionId).toBe("");
    expect(mockSafeInvoke).not.toHaveBeenCalled();
  });

  it("3. applyTodoChangedEvent 命中当前会话时实时更新 todos、todoProgress 与 todoProgressLabel 并返回 true", () => {
    const store = usePlanStore();
    const beforeTodos = createTodoItems([
      { content: "步骤一", status: "pending" },
      { content: "步骤二", status: "pending" },
    ]);

    // 先建立当前会话上下文
    store.todosSessionId = "session-active";
    store.todos = beforeTodos;

    const beforeProgress = store.todoProgress;
    const beforeLabel = store.todoProgressLabel;

    const updatedTodos = createTodoItems([
      { content: "步骤一", status: "completed" },
      { content: "步骤二", status: "in_progress" },
    ]);

    const applied = store.applyTodoChangedEvent(
      "  session-active  ",
      updatedTodos,
    );

    expect(applied).toBe(true);
    expect(store.todosSessionId).toBe("session-active");
    expect(store.todos).toEqual(updatedTodos);
    expect(store.todoProgress).not.toEqual(beforeProgress);
    expect(store.todoProgressLabel).not.toBe(beforeLabel);
    expect(store.todoProgressLabel).toContain("1");
    expect(store.todoProgressLabel).toContain("2");

    // 显式传入 activeSessionId 且匹配时同样应更新并返回 true
    const finalTodos = createTodoItems([
      { content: "步骤一", status: "completed" },
      { content: "步骤二", status: "completed" },
    ]);

    const appliedWithExplicitActive = store.applyTodoChangedEvent(
      "session-next",
      finalTodos,
      "  session-next  ",
    );

    expect(appliedWithExplicitActive).toBe(true);
    expect(store.todosSessionId).toBe("session-next");
    expect(store.todos).toEqual(finalTodos);
  });

  it("4. applyTodoChangedEvent 收到其他后台会话事件或空会话时返回 false 且绝不覆盖前台 todos", () => {
    const store = usePlanStore();
    const foregroundTodos = createTodoItems([
      { content: "前台任务", status: "in_progress" },
    ]);
    const backgroundTodos = createTodoItems([
      { content: "后台串台任务", status: "completed" },
    ]);

    store.todosSessionId = "session-fg";
    store.todos = foregroundTodos;

    // 来自其他后台会话的事件
    expect(
      store.applyTodoChangedEvent("session-bg", backgroundTodos),
    ).toBe(false);
    expect(store.todosSessionId).toBe("session-fg");
    expect(store.todos).toEqual(foregroundTodos);

    // 事件 sessionId 为空或纯空白
    expect(store.applyTodoChangedEvent("", backgroundTodos)).toBe(false);
    expect(store.applyTodoChangedEvent("   ", backgroundTodos)).toBe(false);
    expect(store.todosSessionId).toBe("session-fg");
    expect(store.todos).toEqual(foregroundTodos);

    // 显式传入的 activeSessionId 为空或纯空白
    expect(
      store.applyTodoChangedEvent("session-fg", backgroundTodos, "   "),
    ).toBe(false);
    expect(store.todosSessionId).toBe("session-fg");
    expect(store.todos).toEqual(foregroundTodos);
  });

  it("5. reset() 清空 todos 与 todosSessionId，且后续收到旧会话事件不会重新灌入", async () => {
    const store = usePlanStore();
    const oldTodos = createTodoItems([
      { content: "待清理任务", status: "completed" },
    ]);

    mockSafeInvoke.mockResolvedValueOnce(oldTodos);
    await store.listTodos("session-old");

    expect(store.todosSessionId).toBe("session-old");
    expect(store.todos).toEqual(oldTodos);

    store.reset();

    expect(store.todos).toEqual([]);
    expect(store.todosSessionId).toBe("");

    const appliedAfterReset = store.applyTodoChangedEvent(
      "session-old",
      oldTodos,
    );

    expect(appliedAfterReset).toBe(false);
    expect(store.todos).toEqual([]);
    expect(store.todosSessionId).toBe("");
  });
});

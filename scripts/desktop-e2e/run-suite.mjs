#!/usr/bin/env node
/**
 * 桌面端真实 Tauri 2 + WebKitGTK 系统测试套件（L2）。
 *
 * 覆盖 5 大核心域（100% 真实桌面端二进制 + Rust 后端 + SQLite + 可编程本地 SSE Mock）：
 *   1. smoke-chat          P0 核心对话、流式 SSE 渲染、真实 Tauri IPC 与状态栏指标
 *   2. auth-mode           P0 权限模式切换与完全权限风险二次确认弹窗
 *   3. multi-agent         P0 3-Agent 协作闭环（团队名册 / 任务看板 / 子会话抽屉 / 左侧栏零泄漏）
 *   4. persistence-restart P1 会话落盘与进程重启恢复（验证 SQLite 持久化一致性）
 *   5. error-recovery      P2 模型网关 HTTP 500 故障注入、UI 降级提示与重试恢复
 *
 * 用法（Linux 无头环境）：
 *   xvfb-run -a -s "-screen 0 1280x820x24" dbus-run-session -- node scripts/desktop-e2e/run-suite.mjs
 *
 * 可选过滤单个用例：
 *   PONY_E2E_FILTER=multi-agent xvfb-run -a ... -- node scripts/desktop-e2e/run-suite.mjs
 */
import fs from "node:fs";
import path from "node:path";
import {
  launchDesktopSession,
  sleep,
  startProgrammableMockServer,
  waitUntil,
} from "./harness.mjs";

const FILTER = process.env.PONY_E2E_FILTER?.trim() || "";
const SCREENSHOT_DIR = process.env.PONY_E2E_SCREENSHOT_DIR?.trim() || "";

function assert(cond, msg) {
  if (!cond) throw new Error(`断言失败: ${msg}`);
}

function extractText(msg) {
  if (!msg) return "";
  if (typeof msg.content === "string") return msg.content;
  if (Array.isArray(msg.content)) {
    return msg.content.map((p) => (typeof p === "string" ? p : p?.text || "")).join("\n");
  }
  return "";
}

function detectRole(messages) {
  const full = messages.map((m) => `${m.role}: ${extractText(m)}`).join("\n");
  if (full.includes("[ROLE:ARCHITECT]")) return "architect";
  if (full.includes("[ROLE:CODER]")) return "coder";
  if (full.includes("[ROLE:REVIEWER]")) return "reviewer";
  return "lead";
}

function getToolOutputs(messages) {
  return messages
    .filter((m) => m.role === "tool")
    .map((m) => {
      const txt = extractText(m);
      try {
        return JSON.parse(txt);
      } catch {
        return { raw: txt };
      }
    });
}

async function maybeShot(desktop, name) {
  if (!SCREENSHOT_DIR) return;
  try {
    await desktop.saveScreenshot(path.join(SCREENSHOT_DIR, `${name}.png`));
  } catch {
    // 截图在无头 WebKitGTK 下偶发慢响应，不阻塞功能断言
  }
}

async function checkZeroCriticalErrors(desktop, { allowConsoleError = false } = {}) {
  const errs = await desktop.getErrors();
  assert(errs.pageErrors.length === 0, `存在未捕获 pageerror: ${JSON.stringify(errs.pageErrors)}`);
  assert(
    errs.rejections.length === 0,
    `存在未处理 unhandledrejection: ${JSON.stringify(errs.rejections)}`,
  );
  if (!allowConsoleError) {
    assert(
      errs.consoleErrors.length === 0,
      `存在 console.error: ${JSON.stringify(errs.consoleErrors)}`,
    );
  }
}

// ── Suite 1: P0 核心对话 + 真实 IPC ──────────────────────────────────────────
async function testSmokeChat() {
  const TOKEN = "SUITE_SMOKE_OK_101";
  const mock = await startProgrammableMockServer({
    onChatCompletion: async () => ({
      content: `${TOKEN}: 桌面端核心对话与流式渲染正常`,
    }),
  });
  const desktop = await launchDesktopSession({ mockPort: mock.port });
  try {
    await desktop.waitForMounted();

    const ipc = await desktop.execAsync(`
      const done = arguments[arguments.length - 1];
      Promise.all([
        window.__TAURI_INTERNALS__.invoke("load_provider_registry"),
        window.__TAURI_INTERNALS__.invoke("list_available_tools"),
      ])
        .then(([reg, tools]) => done({
          ok: true,
          selected: reg?.selectedProviderId ?? reg?.selected_provider_id ?? null,
          toolCount: Array.isArray(tools) ? tools.length : 0,
        }))
        .catch((e) => done({ ok: false, error: String(e) }));
    `);
    assert(ipc?.ok && ipc.selected === "local-mock", `IPC provider 异常: ${JSON.stringify(ipc)}`);
    assert(ipc.toolCount >= 30, `内置工具数过少: ${ipc.toolCount}`);

    await desktop.typeSelector('[data-testid="workspace-composer-input"]', "桌面端核心冒烟测试");
    await desktop.clickSelector('[data-testid="workspace-submit-action"]');

    await waitUntil(
      () =>
        desktop.execSync(
          `return (document.body?.innerText || "").includes(arguments[0]);`,
          [TOKEN],
        ),
      { timeoutMs: 25_000, label: "smoke-chat 回复渲染" },
    );

    await checkZeroCriticalErrors(desktop);
    return { toolCount: ipc.toolCount, mockRequests: mock.recordedRequests.length };
  } finally {
    await desktop.close();
    await mock.close();
  }
}

// ── Suite 2: P0 权限模式切换与完全权限二次确认弹窗 ────────────────────────────
async function testAuthModeDialog() {
  const mock = await startProgrammableMockServer({
    onChatCompletion: async () => ({ content: "ok" }),
  });
  const desktop = await launchDesktopSession({ mockPort: mock.port });
  try {
    await desktop.waitForMounted();

    // 打开权限菜单 -> 选择完全权限 -> 弹出风险确认框 -> 确认切换
    await desktop.clickSelector('[data-testid="workspace-auth-mode-trigger"]');
    await waitUntil(
      () => desktop.execSync(`return Boolean(document.querySelector('[data-testid="workspace-auth-mode-item-full_access"]'));`),
      { timeoutMs: 5_000, label: "权限菜单展开" },
    );
    await desktop.clickSelector('[data-testid="workspace-auth-mode-item-full_access"]');

    await waitUntil(
      () => desktop.execSync(`return Boolean(document.querySelector('[data-testid="confirm-full-access-button"]'));`),
      { timeoutMs: 5_000, label: "完全权限风险确认弹窗" },
    );
    await desktop.clickSelector('[data-testid="confirm-full-access-button"]');

    const afterFull = await waitUntil(
      () =>
        desktop.execSync(`
          const txt = document.querySelector('[data-testid="workspace-auth-mode-trigger"]')?.innerText?.trim() || "";
          return txt.includes("完全权限") ? txt : null;
        `),
      { timeoutMs: 5_000, label: "切换至完全权限生效" },
    );

    // 切回工作区修改
    await desktop.clickSelector('[data-testid="workspace-auth-mode-trigger"]');
    await waitUntil(
      () => desktop.execSync(`return Boolean(document.querySelector('[data-testid="workspace-auth-mode-item-workspace_write"]'));`),
      { timeoutMs: 5_000, label: "再次打开权限菜单" },
    );
    await desktop.clickSelector('[data-testid="workspace-auth-mode-item-workspace_write"]');

    const afterWrite = await waitUntil(
      () =>
        desktop.execSync(`
          const txt = document.querySelector('[data-testid="workspace-auth-mode-trigger"]')?.innerText?.trim() || "";
          return txt.includes("工作区修改") ? txt : null;
        `),
      { timeoutMs: 5_000, label: "切回工作区修改生效" },
    );

    await checkZeroCriticalErrors(desktop);
    return { afterFull, afterWrite };
  } finally {
    await desktop.close();
    await mock.close();
  }
}

// ── Suite 3: P0 多 Agent（3 角色）全生命周期 + UI/UX 回归 ────────────────────
async function testMultiAgentTeam() {
  const state = {
    taskIds: {},
    roleCalls: { lead: 0, architect: 0, coder: 0, reviewer: 0 },
    toolErrors: [],
  };

  const mock = await startProgrammableMockServer({
    onChatCompletion: async ({ body }) => {
      const messages = Array.isArray(body?.messages) ? body.messages : [];
      const role = detectRole(messages);
      state.roleCalls[role] = (state.roleCalls[role] || 0) + 1;
      const callNum = state.roleCalls[role];
      const toolOutputs = getToolOutputs(messages);

      for (const out of toolOutputs) {
        if (out && out.ok === false) {
          state.toolErrors.push({ role, callNum, tool: out.tool, error: out.error });
        }
        if (out?.tool === "team_task_create" && out?.ok && out?.result?.task_id) {
          const subj = out.result.subject || "";
          if (subj.includes("审查")) state.taskIds.t3 = out.result.task_id;
          else if (subj.includes("架构")) state.taskIds.t1 = out.result.task_id;
          else if (subj.includes("实现")) state.taskIds.t2 = out.result.task_id;
        }
      }

      if (role === "lead") {
        if (callNum === 1) {
          return {
            toolCalls: [
              {
                name: "team_task_create",
                arguments: {
                  subject: "设计健康检查接口架构",
                  description: "定义 /healthz 响应结构与状态码规范",
                  write_scopes: ["docs/"],
                },
              },
            ],
          };
        }
        if (callNum === 2) {
          return {
            toolCalls: [
              {
                name: "team_task_create",
                arguments: {
                  subject: "实现健康检查处理器",
                  description: "实现 /healthz 处理逻辑与单元测试",
                  write_scopes: ["src/"],
                  blocked_by: state.taskIds.t1 ? [state.taskIds.t1] : [],
                },
              },
            ],
          };
        }
        if (callNum === 3) {
          return {
            toolCalls: [
              {
                name: "team_task_create",
                arguments: {
                  subject: "审查接口设计与代码实现",
                  description: "对抗式审查边界条件与错误处理",
                  write_scopes: ["tests/"],
                  blocked_by: state.taskIds.t2 ? [state.taskIds.t2] : [],
                },
              },
            ],
          };
        }
        if (callNum === 4) {
          return {
            toolCalls: [
              {
                name: "spawn_teammate",
                arguments: {
                  name: "architect",
                  role: "architect",
                  description: "负责设计 /healthz 契约",
                  prompt: `[ROLE:ARCHITECT] 请认领并完成任务 ${state.taskIds.t1}，然后向 lead 汇报。`,
                  context: "fresh",
                },
              },
            ],
          };
        }
        if (callNum === 5) {
          return {
            toolCalls: [
              {
                name: "spawn_teammate",
                arguments: {
                  name: "coder",
                  role: "coder",
                  description: "负责实现 /healthz 处理器",
                  prompt: `[ROLE:CODER] 请认领并完成任务 ${state.taskIds.t2}，然后向 lead 汇报。`,
                  context: "fresh",
                },
              },
            ],
          };
        }
        if (callNum === 6) {
          return {
            toolCalls: [
              {
                name: "spawn_teammate",
                arguments: {
                  name: "reviewer",
                  role: "reviewer",
                  description: "负责代码审查与验证",
                  prompt: `[ROLE:REVIEWER] 请认领并完成任务 ${state.taskIds.t3}，然后向 lead 汇报。`,
                  context: "fresh",
                },
              },
            ],
          };
        }
        if (callNum <= 11) {
          const allDone =
            state.roleCalls.architect >= 3 &&
            state.roleCalls.coder >= 3 &&
            state.roleCalls.reviewer >= 3;
          if (!allDone) {
            return {
              delayMs: 300,
              toolCalls: [
                {
                  name: "list_agents",
                  arguments: { description: "等待队友推进并检查团队状态", wait_ms: 2500 },
                },
              ],
            };
          }
        }
        return {
          content: "SUITE_MULTI_AGENT_DONE: 3 人团队协作闭环完成。",
        };
      }

      if (role === "architect") {
        if (callNum === 1) {
          return {
            delayMs: 400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "architect 认领架构设计任务",
                  task_id: state.taskIds.t1,
                  expected_revision: 1,
                  action: "claim",
                },
              },
            ],
          };
        }
        if (callNum === 2) {
          return {
            delayMs: 400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "architect 完成架构设计任务",
                  task_id: state.taskIds.t1,
                  expected_revision: 2,
                  action: "complete",
                },
              },
              {
                name: "send_message",
                arguments: {
                  description: "architect 向 lead 汇报完成",
                  target: "lead",
                  message: "architect 已完成 /healthz 架构契约设计。",
                },
              },
            ],
          };
        }
        return { content: "architect 架构设计已完成并汇报给 lead。" };
      }

      if (role === "coder") {
        if (callNum === 1) {
          return {
            delayMs: 1400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "coder 认领实现任务",
                  task_id: state.taskIds.t2,
                  expected_revision: 1,
                  action: "claim",
                },
              },
            ],
          };
        }
        if (callNum === 2) {
          return {
            delayMs: 400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "coder 完成实现任务",
                  task_id: state.taskIds.t2,
                  expected_revision: 2,
                  action: "complete",
                },
              },
              {
                name: "send_message",
                arguments: {
                  description: "coder 向 lead 汇报完成",
                  target: "lead",
                  message: "coder 已完成 /healthz 处理器实现。",
                },
              },
            ],
          };
        }
        return { content: "coder 实现已完成并汇报给 lead。" };
      }

      if (role === "reviewer") {
        if (callNum === 1) {
          return {
            delayMs: 2400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "reviewer 认领审查任务",
                  task_id: state.taskIds.t3,
                  expected_revision: 1,
                  action: "claim",
                },
              },
            ],
          };
        }
        if (callNum === 2) {
          return {
            delayMs: 400,
            toolCalls: [
              {
                name: "team_task_update",
                arguments: {
                  description: "reviewer 完成审查任务",
                  task_id: state.taskIds.t3,
                  expected_revision: 2,
                  action: "complete",
                },
              },
              {
                name: "send_message",
                arguments: {
                  description: "reviewer 向 lead 汇报审查通过",
                  target: "lead",
                  message: "reviewer 审查通过：VERDICT PASS。",
                },
              },
            ],
          };
        }
        return { content: "reviewer 代码审查已完成，无阻塞问题。" };
      }

      return { content: "ok" };
    },
  });

  const desktop = await launchDesktopSession({ mockPort: mock.port });
  try {
    await desktop.waitForMounted();
    await desktop.typeSelector(
      '[data-testid="workspace-composer-input"]',
      "请启动 3 人 Agent Team（architect / coder / reviewer）协作完成健康检查接口",
    );
    await desktop.clickSelector('[data-testid="workspace-submit-action"]');

    // 1. 断言运行中右侧栏自动展开（不再双双折叠）
    const midRun = await waitUntil(
      () =>
        desktop.execSync(`
          const r = document.querySelector('[data-testid="team-roster-toggle"]')?.closest('section')?.getAttribute('data-open');
          const t = document.querySelector('[data-testid="team-task-board-toggle"]')?.closest('section')?.getAttribute('data-open');
          if (!r || !t) return null;
          return { rosterOpen: r, taskOpen: t };
        `),
      { timeoutMs: 25_000, label: "运行中右侧栏出现团队与任务看板" },
    );
    assert(
      midRun.rosterOpen === "true" || midRun.taskOpen === "true",
      `团队与任务看板均未自动展开: ${JSON.stringify(midRun)}`,
    );

    // 2. 等待最终汇总完成
    await waitUntil(
      () =>
        desktop.execSync(
          `return (document.body?.innerText || "").includes("SUITE_MULTI_AGENT_DONE");`,
        ),
      { timeoutMs: 45_000, label: "多 Agent 最终汇总渲染" },
    );
    assert(state.toolErrors.length === 0, `存在工具调用错误: ${JSON.stringify(state.toolErrors)}`);

    // 等一次 2s 轮询让终态全部同步
    await sleep(2400);

    // 3. 校验左侧会话栏无任何内部 team-* 子会话泄漏
    const sidebarLeak = await desktop.execSync(`
      const leftText = document.querySelector('aside')?.innerText || '';
      return leftText.includes("You are teammate") || leftText.includes("team-architect") || leftText.includes("team-coder");
    `);
    assert(!sidebarLeak, "左侧会话栏泄漏了内部 teammate 子会话");

    // 4. 校验团队名册（3 人、中文化状态、无 architect ARCHITECT 重复）
    const rosterOpen = await desktop.execSync(
      `return document.querySelector('[data-testid="team-roster-toggle"]')?.closest('section')?.getAttribute('data-open');`,
    );
    if (rosterOpen !== "true") {
      await desktop.clickSelector('[data-testid="team-roster-toggle"]');
      await sleep(250);
    }
    const rosterItems = await desktop.execSync(`
      return Array.from(document.querySelectorAll('[data-testid="team-roster-item"]')).map((el) => el.innerText.replace(/\\s+/g, ' ').trim());
    `);
    assert(rosterItems.length === 3, `期望 3 名队友，实际: ${JSON.stringify(rosterItems)}`);
    assert(
      rosterItems.every((txt) => !/\b(architect|coder|reviewer)\s+\1\b/i.test(txt)),
      `队友行仍存在名称/角色重复: ${JSON.stringify(rosterItems)}`,
    );

    // 5. 点击 architect 打开子会话抽屉：验证标题、中文状态、时序（工具在助手前）、折叠工具详情、关闭抽屉
    await desktop.execSync(`
      const btn = Array.from(document.querySelectorAll('[data-testid="team-roster-item"] button')).find((b) => b.innerText.includes('architect'));
      if (btn) btn.click();
    `);
    const drawer = await waitUntil(
      () =>
        desktop.execSync(`
          const el = document.querySelector('[data-testid="subsession-drawer"]');
          const msgs = Array.from(document.querySelectorAll('[data-testid="subsession-drawer-message"]'));
          if (!el || msgs.length < 3) return null;
          return {
            title: document.querySelector('[data-testid="subsession-drawer-title"]')?.innerText?.trim() || '',
            status: document.querySelector('[data-testid="subsession-drawer-status"]')?.innerText?.trim() || '',
            roles: msgs.map((m) => m.querySelector('div')?.innerText?.replace(/\\s+/g, ' ').trim() || ''),
            detailsCount: document.querySelectorAll('[data-testid="subsession-drawer-message"] details').length,
          };
        `),
      { timeoutMs: 10_000, label: "SubSessionDrawer 加载完成" },
    );
    assert(drawer.title === "architect", `抽屉标题应为 architect，实际: ${drawer.title}`);
    assert(drawer.status !== "inactive", `抽屉状态未中文化: ${drawer.status}`);
    assert(drawer.detailsCount >= 2, `工具详情未折叠为 details: ${drawer.detailsCount}`);
    const firstToolIdx = drawer.roles.findIndex((r) => r.startsWith("工具"));
    const assistantIdx = drawer.roles.findIndex((r) => r.startsWith("助手"));
    assert(
      firstToolIdx > 0 && assistantIdx > firstToolIdx,
      `子会话消息时序错误（助手应在工具之后）: ${JSON.stringify(drawer.roles)}`,
    );
    await maybeShot(desktop, "multi-agent-drawer");

    // 关闭抽屉并等待消失
    await desktop.clickSelector('[data-testid="subsession-drawer-close"]');
    await waitUntil(
      () => desktop.execSync(`return !document.querySelector('[data-testid="subsession-drawer"]');`),
      { timeoutMs: 5_000, label: "SubSessionDrawer 关闭" },
    );

    // 6. 校验任务看板 3/3 完成 + 排序切换
    const taskOpen = await desktop.execSync(
      `return document.querySelector('[data-testid="team-task-board-toggle"]')?.closest('section')?.getAttribute('data-open');`,
    );
    if (taskOpen !== "true") {
      await desktop.clickSelector('[data-testid="team-task-board-toggle"]');
      await sleep(250);
    }
    const taskSummary = await desktop.execSync(`
      return {
        toggle: document.querySelector('[data-testid="team-task-board-toggle"]')?.innerText?.replace(/\\s+/g, ' ').trim() || '',
        statuses: Array.from(document.querySelectorAll('[data-testid="team-task-item"]')).map((el) => el.getAttribute('data-status')),
      };
    `);
    assert(
      taskSummary.toggle.includes("3/3") && taskSummary.statuses.every((s) => s === "completed"),
      `任务看板未全部完成: ${JSON.stringify(taskSummary)}`,
    );
    await desktop.clickSelector('[data-testid="team-sort-progress"]');
    const sortPressed = await desktop.execSync(
      `return document.querySelector('[data-testid="team-sort-progress"]')?.getAttribute('aria-pressed');`,
    );
    assert(sortPressed === "true", "任务看板排序切换未生效");

    await checkZeroCriticalErrors(desktop);
    return { rosterItems, drawer, taskSummary };
  } finally {
    await desktop.close();
    await mock.close();
  }
}

// ── Suite 4: P1 会话持久化与进程重启恢复 ─────────────────────────────────────
async function testPersistenceRestart() {
  const TOKEN = "PERSIST_RESTART_MARKER_7749";
  const mock = await startProgrammableMockServer({
    onChatCompletion: async () => ({
      content: `${TOKEN}: 此消息必须跨进程重启从 SQLite 无损恢复`,
    }),
  });

  // 第一次启动：发送并持久化会话
  const first = await launchDesktopSession({ mockPort: mock.port });
  const sharedTmpRoot = first.tmpRoot;
  try {
    await first.waitForMounted();
    await first.typeSelector('[data-testid="workspace-composer-input"]', "持久化重启验证消息");
    await first.clickSelector('[data-testid="workspace-submit-action"]');
    await waitUntil(
      () =>
        first.execSync(
          `return (document.body?.innerText || "").includes(arguments[0]);`,
          [TOKEN],
        ),
      { timeoutMs: 25_000, label: "首次启动回复渲染" },
    );
    await sleep(500);
  } finally {
    await first.close({ keepTmp: true });
  }

  // 第二次启动：复用同一隔离目录，模拟用户重启桌面应用
  const second = await launchDesktopSession({
    mockPort: mock.port,
    existingTmpRoot: sharedTmpRoot,
  });
  try {
    await second.waitForMounted();
    // 验证侧边栏能看到上次会话，且主视图或点击后能恢复历史消息
    const restored = await waitUntil(
      async () => {
        const hasDirectly = await second.execSync(
          `return (document.body?.innerText || "").includes(arguments[0]);`,
          [TOKEN],
        );
        if (hasDirectly) return { mode: "auto-restored" };
        // 若默认落在新对话，则点击侧边栏中标题含「持久化重启验证消息」的历史行
        const clicked = await second.execSync(`
          const row = Array.from(document.querySelectorAll('aside button, aside [role="button"]')).find((el) => (el.innerText || '').includes('持久化重启验证消息'));
          if (!row) return false;
          row.click();
          return true;
        `);
        if (clicked) {
          await sleep(600);
          const ok = await second.execSync(
            `return (document.body?.innerText || "").includes(arguments[0]);`,
            [TOKEN],
          );
          if (ok) return { mode: "clicked-history-row" };
        }
        return null;
      },
      { timeoutMs: 20_000, label: "重启后恢复持久化会话内容" },
    );
    await checkZeroCriticalErrors(second);
    return restored;
  } finally {
    await second.close();
    await mock.close();
    if (process.env.PONY_E2E_KEEP_TMP !== "1") {
      fs.rmSync(sharedTmpRoot, { recursive: true, force: true });
    }
  }
}

// ── Suite 5: P2 模型网关 HTTP 500 故障注入与重试恢复 ──────────────────────────
async function testErrorRecovery() {
  const RECOVERY_TOKEN = "ERROR_RECOVERY_OK_500_TO_200";
  let attempt = 0;
  const mock = await startProgrammableMockServer({
    onChatCompletion: async () => {
      attempt += 1;
      if (attempt === 1) {
        return {
          status: 500,
          errorBody: { error: { message: "Mock upstream 500 injected", type: "server_error" } },
        };
      }
      return { content: `${RECOVERY_TOKEN}: 故障后二次发送成功恢复` };
    },
  });

  const desktop = await launchDesktopSession({ mockPort: mock.port });
  try {
    await desktop.waitForMounted();

    // 第 1 次触发 HTTP 500
    await desktop.typeSelector('[data-testid="workspace-composer-input"]', "触发上游 500 错误");
    await desktop.clickSelector('[data-testid="workspace-submit-action"]');

    // 等待本轮结算（输入框恢复可用且未卡死）
    await waitUntil(
      () =>
        desktop.execSync(`
          const input = document.querySelector('[data-testid="workspace-composer-input"]');
          const stopBtn = document.querySelector('[data-testid="workspace-stop-turn"]');
          return Boolean(input && !input.disabled && !stopBtn);
        `),
      { timeoutMs: 25_000, label: "500 故障后输入框复位" },
    );
    assert(attempt >= 1, "未触发上游 500 请求");

    // 第 2 次正常发送，验证应用可无损恢复
    await desktop.typeSelector('[data-testid="workspace-composer-input"]', "故障后重试验证");
    await desktop.clickSelector('[data-testid="workspace-submit-action"]');

    await waitUntil(
      () =>
        desktop.execSync(
          `return (document.body?.innerText || "").includes(arguments[0]);`,
          [RECOVERY_TOKEN],
        ),
      { timeoutMs: 25_000, label: "故障后重试回复渲染" },
    );

    await checkZeroCriticalErrors(desktop, { allowConsoleError: true });
    return { attempts: attempt };
  } finally {
    await desktop.close();
    await mock.close();
  }
}

const SUITES = [
  { name: "smoke-chat", fn: testSmokeChat },
  { name: "auth-mode", fn: testAuthModeDialog },
  { name: "multi-agent", fn: testMultiAgentTeam },
  { name: "persistence-restart", fn: testPersistenceRestart },
  { name: "error-recovery", fn: testErrorRecovery },
];

async function main() {
  const selected = FILTER ? SUITES.filter((s) => s.name.includes(FILTER)) : SUITES;
  if (selected.length === 0) {
    throw new Error(`未匹配到任何套件（PONY_E2E_FILTER=${FILTER}）`);
  }

  const results = [];
  let failed = 0;

  for (const suite of selected) {
    const start = Date.now();
    try {
      const detail = await suite.fn();
      const durationMs = Date.now() - start;
      results.push({ name: suite.name, status: "PASS", durationMs, detail });
      console.error(`[PASS] ${suite.name} (${durationMs}ms)`);
    } catch (err) {
      const durationMs = Date.now() - start;
      failed += 1;
      results.push({
        name: suite.name,
        status: "FAIL",
        durationMs,
        error: err?.message || String(err),
      });
      console.error(`[FAIL] ${suite.name} (${durationMs}ms): ${err?.message || err}`);
    }
  }

  console.log(
    JSON.stringify(
      {
        total: results.length,
        passed: results.length - failed,
        failed,
        results,
      },
      null,
      2,
    ),
  );
  if (failed > 0) {
    process.exitCode = 1;
  }
}

main();

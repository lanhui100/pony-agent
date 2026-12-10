#!/usr/bin/env node
/**
 * 桌面端（Tauri 2 + WebKitGTK + Rust 后端）最小真实端到端冒烟测试脚本。
 *
 * 链路：
 *   xvfb-run + dbus-run-session
 *     -> tauri-driver (W3C WebDriver)
 *     -> target/debug/pony-agent (真实 Tauri 进程 + WebKitGTK + pony-agent-core)
 *     -> 本地 OpenAI SSE Mock 网关
 *
 * 用法（Linux 无头环境）：
 *   xvfb-run -a dbus-run-session -- node scripts/tauri-real-e2e-smoke.mjs
 *
 * 可选环境变量：
 *   PONY_TAURI_BIN        指定桌面端二进制路径（默认 target/debug/pony-agent）
 *   PONY_E2E_SCREENSHOT   指定截图保存路径（默认不落盘到仓库目录）
 *   PONY_E2E_KEEP_TMP     设为 1 时保留临时隔离目录便于排错
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const HOST = "127.0.0.1";
const EXPECTED_REPLY_TOKEN = "DESKTOP_REAL_E2E_OK_9F3A";
const TEST_USER_PROMPT = "请执行桌面端真实 E2E 冒烟确认";

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function findAvailablePort(host = HOST) {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, host, () => {
      const addr = server.address();
      if (!addr || typeof addr === "string") {
        server.close(() => reject(new Error("无法分配本地空闲端口")));
        return;
      }
      const { port } = addr;
      server.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

async function waitForPort(host, port, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const open = await new Promise((resolve) => {
      const socket = net.createConnection({ host, port });
      socket.once("connect", () => {
        socket.destroy();
        resolve(true);
      });
      socket.once("error", () => {
        socket.destroy();
        resolve(false);
      });
    });
    if (open) return;
    await sleep(200);
  }
  throw new Error(`等待端口 ${host}:${port} 超时（${timeoutMs}ms）`);
}

function startMockOpenAiServer() {
  const recordedRequests = [];

  const server = http.createServer((req, res) => {
    let rawBody = "";
    req.on("data", (chunk) => {
      rawBody += chunk;
    });
    req.on("end", () => {
      let parsedBody = null;
      try {
        parsedBody = rawBody ? JSON.parse(rawBody) : null;
      } catch {
        parsedBody = rawBody;
      }
      recordedRequests.push({
        method: req.method,
        url: req.url,
        hasAuthHeader: Boolean(req.headers.authorization),
        model: parsedBody?.model ?? null,
        stream: Boolean(parsedBody?.stream),
      });

      if (req.url?.includes("/models")) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            object: "list",
            data: [{ id: "mock-desktop-model", object: "model" }],
          }),
        );
        return;
      }

      if (req.url?.includes("/chat/completions")) {
        const replyText = `${EXPECTED_REPLY_TOKEN}: 真实桌面端 Rust 后端与 WebView 链路畅通`;
        if (parsedBody?.stream) {
          res.writeHead(200, {
            "content-type": "text/event-stream; charset=utf-8",
            "cache-control": "no-cache",
            connection: "keep-alive",
          });
          const chunk1 = {
            id: "chatcmpl-desktop-e2e",
            object: "chat.completion.chunk",
            created: Math.floor(Date.now() / 1000),
            model: parsedBody?.model || "mock-desktop-model",
            choices: [
              {
                index: 0,
                delta: { role: "assistant", content: replyText },
                finish_reason: null,
              },
            ],
          };
          const chunk2 = {
            id: "chatcmpl-desktop-e2e",
            object: "chat.completion.chunk",
            created: Math.floor(Date.now() / 1000),
            model: parsedBody?.model || "mock-desktop-model",
            choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
            usage: { prompt_tokens: 18, completion_tokens: 12, total_tokens: 30 },
          };
          res.write(`data: ${JSON.stringify(chunk1)}\n\n`);
          res.write(`data: ${JSON.stringify(chunk2)}\n\n`);
          res.write("data: [DONE]\n\n");
          res.end();
        } else {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(
            JSON.stringify({
              id: "chatcmpl-desktop-e2e",
              object: "chat.completion",
              created: Math.floor(Date.now() / 1000),
              model: parsedBody?.model || "mock-desktop-model",
              choices: [
                {
                  index: 0,
                  message: { role: "assistant", content: replyText },
                  finish_reason: "stop",
                },
              ],
              usage: { prompt_tokens: 18, completion_tokens: 12, total_tokens: 30 },
            }),
          );
        }
        return;
      }

      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: `Unhandled mock path: ${req.url}` }));
    });
  });

  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, HOST, () => {
      const addr = server.address();
      resolve({
        server,
        port: addr.port,
        recordedRequests,
        close: () => new Promise((done) => server.close(() => done())),
      });
    });
  });
}

async function wdRequest(baseUrl, method, endpoint, body) {
  const res = await fetch(`${baseUrl}${endpoint}`, {
    method,
    headers: body !== undefined ? { "content-type": "application/json" } : undefined,
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    throw new Error(`WebDriver ${method} ${endpoint} 返回非 JSON (${res.status}): ${text.slice(0, 300)}`);
  }
  if (!res.ok) {
    throw new Error(
      `WebDriver ${method} ${endpoint} 失败 (${res.status}): ${JSON.stringify(json?.value ?? json)}`,
    );
  }
  return json?.value;
}

async function waitUntil(fn, { timeoutMs = 25_000, intervalMs = 300, label = "condition" } = {}) {
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (err) {
      lastError = err;
    }
    await sleep(intervalMs);
  }
  throw new Error(
    `等待 ${label} 超时（${timeoutMs}ms）${lastError ? `；最后一次错误: ${lastError.message}` : ""}`,
  );
}

function getElementId(el) {
  if (!el || typeof el !== "object") return null;
  return el["element-6066-11e4-a52e-4f735466cecf"] ?? el.ELEMENT ?? null;
}

async function main() {
  const appBinary = path.resolve(
    process.cwd(),
    process.env.PONY_TAURI_BIN || "target/debug/pony-agent",
  );
  if (!fs.existsSync(appBinary)) {
    throw new Error(
      `未找到桌面端二进制：${appBinary}\n请先运行：npx tauri build --debug --no-bundle`,
    );
  }

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pony-desktop-e2e-"));
  const xdgConfigHome = path.join(tmpRoot, "config");
  const xdgDataHome = path.join(tmpRoot, "data");
  const xdgCacheHome = path.join(tmpRoot, "cache");
  const xdgRuntimeDir = path.join(tmpRoot, "runtime");
  const ponyDataDir = path.join(tmpRoot, "pony-data");
  for (const dir of [xdgConfigHome, xdgDataHome, xdgCacheHome, xdgRuntimeDir, ponyDataDir]) {
    fs.mkdirSync(dir, { recursive: true });
  }
  fs.chmodSync(xdgRuntimeDir, 0o700);

  const mock = await startMockOpenAiServer();
  const providerConfigDir = path.join(xdgConfigHome, "pony-agent");
  fs.mkdirSync(providerConfigDir, { recursive: true });
  fs.writeFileSync(
    path.join(providerConfigDir, "providers.json"),
    JSON.stringify(
      {
        providers: [
          {
            id: "local-mock",
            name: "LocalMock",
            protocol: "openai-completions",
            base_url: `http://${HOST}:${mock.port}/v1`,
            api_key_env_var: "LOCALMOCK_API_KEY",
            api_key_value: "demo-key",
            supported_protocols: ["openai-completions"],
            endpoints: [],
            models: [
              {
                id: "mock-desktop-model",
                name: "Mock Desktop Model",
                model: "mock-desktop-model",
                temperature: 0.1,
                maxOutputTokens: 2048,
                capabilityPreset: "open-ai-chat",
                capabilities: { contextWindowTokens: 128000 },
              },
            ],
            selected_model_id: "mock-desktop-model",
          },
        ],
        selected_provider_id: "local-mock",
      },
      null,
      2,
    ),
  );

  const driverPort = await findAvailablePort(HOST);
  const nativePort = await findAvailablePort(HOST);
  const driverBaseUrl = `http://${HOST}:${driverPort}`;
  const driverLogs = [];

  const driverProc = spawn(
    "tauri-driver",
    ["--port", String(driverPort), "--native-port", String(nativePort)],
    {
      cwd: process.cwd(),
      env: {
        ...process.env,
        XDG_CONFIG_HOME: xdgConfigHome,
        XDG_DATA_HOME: xdgDataHome,
        XDG_CACHE_HOME: xdgCacheHome,
        XDG_RUNTIME_DIR: xdgRuntimeDir,
        PONY_AGENT_DATA_DIR: ponyDataDir,
        LOCALMOCK_API_KEY: "demo-key",
        // 无头 Xvfb 下关闭 WebKitGTK 硬件合成与 DMABUF，避免渲染黑屏或崩溃
        WEBKIT_DISABLE_COMPOSITING_MODE: "1",
        WEBKIT_DISABLE_DMABUF_RENDERER: "1",
        LIBGL_ALWAYS_SOFTWARE: "1",
      },
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  driverProc.stdout.on("data", (chunk) => driverLogs.push(`[stdout] ${chunk.toString()}`));
  driverProc.stderr.on("data", (chunk) => driverLogs.push(`[stderr] ${chunk.toString()}`));

  let sessionId = null;

  try {
    await waitForPort(HOST, driverPort, 15_000);

    // 1. 拉起真实桌面端进程并建立 WebDriver 会话
    const session = await wdRequest(driverBaseUrl, "POST", "/session", {
      capabilities: {
        alwaysMatch: {
          "tauri:options": {
            application: appBinary,
          },
        },
      },
    });
    sessionId = session?.sessionId;
    if (!sessionId) {
      throw new Error(`创建 WebDriver 会话未返回 sessionId: ${JSON.stringify(session)}`);
    }

    const execSync = (script, args = []) =>
      wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/execute/sync`, { script, args });
    const execAsync = (script, args = []) =>
      wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/execute/async`, { script, args });

    // 设置异步脚本超时（供 IPC 调用）
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/timeouts`, {
      script: 15_000,
    });

    // 2. 等待真实 Tauri WebView + Vue 应用挂载完成
    const mountState = await waitUntil(
      () =>
        execSync(`
          const hasTauri = Boolean(window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === "function");
          const loadingGone = !document.getElementById("app-loading-screen");
          const composer = document.querySelector('[data-testid="workspace-composer-input"]');
          if (!hasTauri || !loadingGone || !composer) return null;
          return {
            title: document.title,
            hasTauri,
            composerTag: composer.tagName,
            composerVisible: composer.offsetParent !== null,
          };
        `),
      { timeoutMs: 30_000, label: "桌面端 Vue 主界面挂载" },
    );

    // 3. 验证真实 Rust 后端 IPC（读取隔离环境中的 providers.json 与内置工具列表）
    const ipcCheck = await execAsync(`
      const done = arguments[arguments.length - 1];
      Promise.all([
        window.__TAURI_INTERNALS__.invoke("load_provider_registry"),
        window.__TAURI_INTERNALS__.invoke("list_available_tools"),
      ])
        .then(([registry, tools]) => {
          done({
            ok: true,
            selectedProviderId: registry?.selectedProviderId ?? registry?.selected_provider_id ?? null,
            providerCount: Array.isArray(registry?.providers) ? registry.providers.length : 0,
            toolCount: Array.isArray(tools) ? tools.length : 0,
          });
        })
        .catch((err) => done({ ok: false, error: String(err) }));
    `);
    if (!ipcCheck?.ok || ipcCheck.selectedProviderId !== "local-mock" || ipcCheck.toolCount === 0) {
      throw new Error(`Tauri Rust IPC 校验失败: ${JSON.stringify(ipcCheck)}`);
    }

    // 4. 通过真实 WebDriver 键入消息并点击发送按钮
    const composerEl = await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element`, {
      using: "css selector",
      value: '[data-testid="workspace-composer-input"]',
    });
    const composerId = getElementId(composerEl);
    if (!composerId) {
      throw new Error("无法定位 workspace-composer-input 元素");
    }
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${composerId}/click`, {});
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${composerId}/value`, {
      text: TEST_USER_PROMPT,
    });

    const submitEl = await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element`, {
      using: "css selector",
      value: '[data-testid="workspace-submit-action"]',
    });
    const submitId = getElementId(submitEl);
    if (!submitId) {
      throw new Error("无法定位 workspace-submit-action 按钮");
    }
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${submitId}/click`, {});

    // 5. 等待真实 Rust 后端请求本地 Mock 网关，并在 WebView DOM 中渲染出助手回复
    const roundtrip = await waitUntil(
      async () => {
        const hitMock = mock.recordedRequests.some((r) => r.url?.includes("/chat/completions"));
        if (!hitMock) return null;
        const domCheck = await execSync(
          `
          const token = arguments[0];
          const text = document.body?.innerText || "";
          if (!text.includes(token)) return null;
          return {
            foundToken: true,
            bodyLength: text.length,
          };
          `,
          [EXPECTED_REPLY_TOKEN],
        );
        return domCheck;
      },
      { timeoutMs: 30_000, label: "桌面端真实对话往返与 SSE 回复渲染" },
    );

    // 6. 截取真实桌面窗口截图（可选落盘）
    const screenshotBase64 = await wdRequest(
      driverBaseUrl,
      "GET",
      `/session/${sessionId}/screenshot`,
    );
    let screenshotPath = null;
    if (process.env.PONY_E2E_SCREENSHOT && screenshotBase64) {
      screenshotPath = path.resolve(process.cwd(), process.env.PONY_E2E_SCREENSHOT);
      fs.mkdirSync(path.dirname(screenshotPath), { recursive: true });
      fs.writeFileSync(screenshotPath, Buffer.from(screenshotBase64, "base64"));
    }

    const summary = {
      status: "PASS",
      binary: appBinary,
      mountState,
      ipcCheck,
      mockRequests: mock.recordedRequests,
      roundtrip,
      screenshotBytes: screenshotBase64 ? Buffer.from(screenshotBase64, "base64").length : 0,
      screenshotPath,
    };
    console.log(JSON.stringify(summary, null, 2));
  } catch (err) {
    console.error("DESKTOP_REAL_E2E_FAILED:", err?.stack || err);
    if (driverLogs.length) {
      console.error("--- tauri-driver logs ---\n" + driverLogs.join(""));
    }
    process.exitCode = 1;
  } finally {
    if (sessionId) {
      await wdRequest(driverBaseUrl, "DELETE", `/session/${sessionId}`).catch(() => {});
    }
    driverProc.kill("SIGTERM");
    await sleep(300);
    if (!driverProc.killed) {
      driverProc.kill("SIGKILL");
    }
    await mock.close();
    if (process.env.PONY_E2E_KEEP_TMP !== "1") {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  }
}

main();

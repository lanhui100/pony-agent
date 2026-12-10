/**
 * 桌面端真实 Tauri 2 + WebKitGTK E2E 测试基础设施。
 *
 * 提供：
 * - 隔离临时目录（XDG_CONFIG_HOME / XDG_DATA_HOME / XDG_RUNTIME_DIR / PONY_AGENT_DATA_DIR）
 * - 可编程本地 OpenAI SSE Mock 网关（支持文本流、tool_calls 流、可控延迟、错误注入）
 * - tauri-driver (W3C WebDriver) 会话生命周期、元素操作、脚本执行、截图与错误采集
 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";

export const LOCAL_HOST = "127.0.0.1";

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export function findAvailablePort(host = LOCAL_HOST) {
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

export async function waitForPort(host, port, timeoutMs = 15_000) {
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
    await sleep(150);
  }
  throw new Error(`等待端口 ${host}:${port} 超时（${timeoutMs}ms）`);
}

export async function waitUntil(
  fn,
  { timeoutMs = 30_000, intervalMs = 250, label = "condition" } = {},
) {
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

/**
 * 启动可编程本地 OpenAI 兼容 SSE Mock 服务器。
 *
 * `onChatCompletion(ctx)` 返回对象：
 * - `{ status, errorBody }`: 注入 HTTP 错误
 * - `{ delayMs, content, reasoningContent, toolCalls, usage }`:
 *     `toolCalls` 形如 `[{ id, name, arguments }]`（arguments 可为对象或字符串）
 */
export function startProgrammableMockServer({ onChatCompletion }) {
  const recordedRequests = [];
  let reqSeq = 0;

  const server = http.createServer((req, res) => {
    let rawBody = "";
    req.on("data", (chunk) => {
      rawBody += chunk;
    });
    req.on("end", async () => {
      let body = null;
      try {
        body = rawBody ? JSON.parse(rawBody) : null;
      } catch {
        body = rawBody;
      }

      const seq = ++reqSeq;
      const entry = {
        seq,
        at: Date.now(),
        method: req.method,
        url: req.url,
        hasAuthHeader: Boolean(req.headers.authorization),
        model: body?.model ?? null,
        stream: Boolean(body?.stream),
        messageCount: Array.isArray(body?.messages) ? body.messages.length : 0,
      };
      recordedRequests.push(entry);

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

      if (!req.url?.includes("/chat/completions")) {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: `Unhandled mock path: ${req.url}` }));
        return;
      }

      try {
        const reply = await onChatCompletion({ seq, req, body, recordedRequests });
        if (reply?.delayMs) {
          await sleep(reply.delayMs);
        }

        if (reply?.status && reply.status >= 400) {
          res.writeHead(reply.status, { "content-type": "application/json" });
          res.end(
            typeof reply.errorBody === "string"
              ? reply.errorBody
              : JSON.stringify(
                  reply.errorBody ?? {
                    error: { message: `Mock error ${reply.status}`, type: "mock_error" },
                  },
                ),
          );
          return;
        }

        const model = body?.model || "mock-desktop-model";
        const id = `chatcmpl-mock-${seq}`;
        const created = Math.floor(Date.now() / 1000);
        const usage = reply?.usage ?? {
          prompt_tokens: 42,
          completion_tokens: 24,
          total_tokens: 66,
        };
        const toolCalls = Array.isArray(reply?.toolCalls) ? reply.toolCalls : [];
        const hasToolCalls = toolCalls.length > 0;
        const finishReason = hasToolCalls ? "tool_calls" : "stop";

        if (body?.stream) {
          res.writeHead(200, {
            "content-type": "text/event-stream; charset=utf-8",
            "cache-control": "no-cache",
            connection: "keep-alive",
          });

          if (reply?.reasoningContent) {
            res.write(
              `data: ${JSON.stringify({
                id,
                object: "chat.completion.chunk",
                created,
                model,
                choices: [
                  {
                    index: 0,
                    delta: { role: "assistant", reasoning_content: reply.reasoningContent },
                    finish_reason: null,
                  },
                ],
              })}\n\n`,
            );
          }

          if (reply?.content) {
            res.write(
              `data: ${JSON.stringify({
                id,
                object: "chat.completion.chunk",
                created,
                model,
                choices: [
                  {
                    index: 0,
                    delta: { role: "assistant", content: reply.content },
                    finish_reason: null,
                  },
                ],
              })}\n\n`,
            );
          }

          if (hasToolCalls) {
            for (let index = 0; index < toolCalls.length; index += 1) {
              const tc = toolCalls[index];
              res.write(
                `data: ${JSON.stringify({
                  id,
                  object: "chat.completion.chunk",
                  created,
                  model,
                  choices: [
                    {
                      index: 0,
                      delta: {
                        role: "assistant",
                        tool_calls: [
                          {
                            index,
                            id: tc.id || `call_${seq}_${index}`,
                            type: "function",
                            function: {
                              name: tc.name,
                              arguments:
                                typeof tc.arguments === "string"
                                  ? tc.arguments
                                  : JSON.stringify(tc.arguments ?? {}),
                            },
                          },
                        ],
                      },
                      finish_reason: null,
                    },
                  ],
                })}\n\n`,
              );
            }
          }

          if (reply?.abortMidStream) {
            res.destroy();
            return;
          }

          res.write(
            `data: ${JSON.stringify({
              id,
              object: "chat.completion.chunk",
              created,
              model,
              choices: [{ index: 0, delta: {}, finish_reason: finishReason }],
              usage,
            })}\n\n`,
          );
          res.write("data: [DONE]\n\n");
          res.end();
        } else {
          res.writeHead(200, { "content-type": "application/json" });
          const message = {
            role: "assistant",
            content: reply?.content ?? (hasToolCalls ? null : ""),
          };
          if (hasToolCalls) {
            message.tool_calls = toolCalls.map((tc, index) => ({
              id: tc.id || `call_${seq}_${index}`,
              type: "function",
              function: {
                name: tc.name,
                arguments:
                  typeof tc.arguments === "string"
                    ? tc.arguments
                    : JSON.stringify(tc.arguments ?? {}),
              },
            }));
          }
          res.end(
            JSON.stringify({
              id,
              object: "chat.completion",
              created,
              model,
              choices: [{ index: 0, message, finish_reason: finishReason }],
              usage,
            }),
          );
        }
      } catch (err) {
        res.writeHead(500, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: String(err) } }));
      }
    });
  });

  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, LOCAL_HOST, () => {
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

async function wdRequest(baseUrl, method, endpoint, body, timeoutMs = 15_000) {
  const res = await fetch(`${baseUrl}${endpoint}`, {
    method,
    headers: body !== undefined ? { "content-type": "application/json" } : undefined,
    body: body !== undefined ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    throw new Error(`WebDriver ${method} ${endpoint} 非 JSON (${res.status}): ${text.slice(0, 300)}`);
  }
  if (!res.ok) {
    throw new Error(
      `WebDriver ${method} ${endpoint} 失败 (${res.status}): ${JSON.stringify(json?.value ?? json)}`,
    );
  }
  return json?.value;
}

function getElementId(el) {
  if (!el || typeof el !== "object") return null;
  return el["element-6066-11e4-a52e-4f735466cecf"] ?? el.ELEMENT ?? null;
}

/**
 * 创建隔离环境并启动真实桌面端 WebDriver 会话。
 */
export async function launchDesktopSession({
  mockPort,
  binaryPath,
  existingTmpRoot = null,
  workspaceDir = null,
} = {}) {
  const appBinary = path.resolve(
    process.cwd(),
    binaryPath || process.env.PONY_TAURI_BIN || "target/debug/pony-agent",
  );
  if (!fs.existsSync(appBinary)) {
    throw new Error(
      `未找到桌面端二进制：${appBinary}\n请先运行：npx tauri build --debug --no-bundle`,
    );
  }

  const ownedTmp = !existingTmpRoot;
  const tmpRoot = existingTmpRoot || fs.mkdtempSync(path.join(os.tmpdir(), "pony-desktop-e2e-"));
  const xdgConfigHome = path.join(tmpRoot, "config");
  const xdgDataHome = path.join(tmpRoot, "data");
  const xdgCacheHome = path.join(tmpRoot, "cache");
  const xdgRuntimeDir = path.join(tmpRoot, "runtime");
  const ponyDataDir = path.join(tmpRoot, "pony-data");
  const testWorkspace = workspaceDir || path.join(tmpRoot, "workspace");

  for (const dir of [
    xdgConfigHome,
    xdgDataHome,
    xdgCacheHome,
    xdgRuntimeDir,
    ponyDataDir,
    testWorkspace,
  ]) {
    fs.mkdirSync(dir, { recursive: true });
  }
  fs.chmodSync(xdgRuntimeDir, 0o700);

  if (mockPort) {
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
              base_url: `http://${LOCAL_HOST}:${mockPort}/v1`,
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
                  maxOutputTokens: 4096,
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
  }

  const driverPort = await findAvailablePort(LOCAL_HOST);
  const nativePort = await findAvailablePort(LOCAL_HOST);
  const driverBaseUrl = `http://${LOCAL_HOST}:${driverPort}`;
  const driverLogs = [];

  const driverProc = spawn(
    "tauri-driver",
    ["--port", String(driverPort), "--native-port", String(nativePort)],
    {
      cwd: testWorkspace,
      env: {
        ...process.env,
        XDG_CONFIG_HOME: xdgConfigHome,
        XDG_DATA_HOME: xdgDataHome,
        XDG_CACHE_HOME: xdgCacheHome,
        XDG_RUNTIME_DIR: xdgRuntimeDir,
        PONY_AGENT_DATA_DIR: ponyDataDir,
        LOCALMOCK_API_KEY: "demo-key",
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
    await waitForPort(LOCAL_HOST, driverPort, 15_000);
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
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/timeouts`, {
      script: 20_000,
    });
  } catch (err) {
    driverProc.kill("SIGKILL");
    if (ownedTmp && process.env.PONY_E2E_KEEP_TMP !== "1") {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
    throw err;
  }

  const execSync = (script, args = []) =>
    wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/execute/sync`, { script, args });
  const execAsync = (script, args = []) =>
    wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/execute/async`, { script, args });

  async function findElement(cssSelector) {
    const el = await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element`, {
      using: "css selector",
      value: cssSelector,
    });
    const id = getElementId(el);
    if (!id) throw new Error(`找不到元素: ${cssSelector}`);
    return id;
  }

  async function clickSelector(cssSelector) {
    const id = await findElement(cssSelector);
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${id}/click`, {});
  }

  async function typeSelector(cssSelector, text) {
    const id = await findElement(cssSelector);
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${id}/click`, {});
    await wdRequest(driverBaseUrl, "POST", `/session/${sessionId}/element/${id}/value`, { text });
  }

  async function waitForMounted(timeoutMs = 30_000) {
    const state = await waitUntil(
      () =>
        execSync(`
          const hasTauri = Boolean(window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === "function");
          const loadingGone = !document.getElementById("app-loading-screen");
          const composer = document.querySelector('[data-testid="workspace-composer-input"]');
          if (!hasTauri || !loadingGone || !composer) return null;
          return {
            title: document.title,
            hasTauri,
            composerVisible: composer.offsetParent !== null,
          };
        `),
      { timeoutMs, label: "桌面端 Vue 主界面挂载" },
    );

    // 挂载前端错误探针，捕获运行期 console.error / pageerror / unhandledrejection
    await execSync(`
      if (!window.__PONY_E2E_PROBE__) {
        const probe = { consoleErrors: [], pageErrors: [], rejections: [] };
        const origErr = console.error.bind(console);
        console.error = (...args) => {
          probe.consoleErrors.push(args.map((a) => (typeof a === "string" ? a : String(a))).join(" "));
          origErr(...args);
        };
        window.addEventListener("error", (e) => {
          probe.pageErrors.push(e.message || String(e.error || e));
        });
        window.addEventListener("unhandledrejection", (e) => {
          probe.rejections.push(String(e.reason || e));
        });
        window.__PONY_E2E_PROBE__ = probe;
      }
    `);

    return state;
  }

  async function getErrors() {
    return await execSync(`return window.__PONY_E2E_PROBE__ || { consoleErrors: [], pageErrors: [], rejections: [] };`);
  }

  async function saveScreenshot(filePath) {
    const base64 = await wdRequest(driverBaseUrl, "GET", `/session/${sessionId}/screenshot`);
    if (filePath && base64) {
      fs.mkdirSync(path.dirname(filePath), { recursive: true });
      fs.writeFileSync(filePath, Buffer.from(base64, "base64"));
    }
    return base64 ? Buffer.from(base64, "base64").length : 0;
  }

  function readRustLogLines() {
    const candidates = [
      path.join(xdgDataHome, "com.pony.agent", "logs", "pony-agent.log"),
      path.join(ponyDataDir, "logs", "pony-agent.log"),
    ];
    for (const p of candidates) {
      if (fs.existsSync(p)) {
        return { path: p, content: fs.readFileSync(p, "utf8") };
      }
    }
    return { path: null, content: "" };
  }

  async function close({ keepTmp = false } = {}) {
    if (sessionId) {
      await wdRequest(driverBaseUrl, "DELETE", `/session/${sessionId}`).catch(() => {});
      sessionId = null;
    }
    driverProc.kill("SIGTERM");
    await sleep(350);
    if (!driverProc.killed) {
      driverProc.kill("SIGKILL");
    }
    if (ownedTmp && !keepTmp && process.env.PONY_E2E_KEEP_TMP !== "1") {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  }

  return {
    appBinary,
    tmpRoot,
    testWorkspace,
    driverLogs,
    execSync,
    execAsync,
    findElement,
    clickSelector,
    typeSelector,
    waitForMounted,
    getErrors,
    saveScreenshot,
    readRustLogLines,
    close,
  };
}

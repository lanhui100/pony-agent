#!/usr/bin/env node
/**
 * scripts/pre-push-check.mjs —— L2 pre-push 变更面动态路由与非阻塞增量检查（ADR 2026-12-16 §2）。
 *
 * 契约：
 *   1. 从 stdin 读取 git pre-push refs（每行 `<local_ref> <local_sha> <remote_ref> <remote_sha>`）。
 *   2. 全部记录为纯删除（local_sha 全 0）或纯 Tag 推送（local_ref/remote_ref 以 refs/tags/ 开头）→ 直接放行（< 1s）。
 *   3. 已有远端分支用 `remote_sha..local_sha`；新分支用 `git merge-base <local_sha> origin/main` 计算变更文件，
 *      复用 `scripts/ci-scope.mjs` 的 `classifyFiles()` 判定变更面（单一真值源）。
 *   4. Fail-safe 边界：若无 `origin/main`、浅克隆、merge-base/diff 失败或 ref 行格式异常，
 *      显式打印告警并降级执行 `npm run typecheck`（若有 node_modules）+ `check:fast`（受冷 worktree/跳过开关/非阻塞护栏保护），
 *      绝不静默当纯文档放行。
 *   5. 动态路由：
 *      - 纯文档/空变更 → 直接放行（< 1s）。
 *      - 前端变更 → 存在 `node_modules` 时执行 `npm run typecheck`，缺失时提示建软链并跳过。
 *      - Rust 变更 → `PONY_SKIP_PUSH_RUST_CHECK=1` 时跳过；无 `target-check`（冷 worktree）时提示跳过；
 *        1-4 个受影响 crate 且无根配置/全局文件改动时执行 `invoke-rust-target.mjs check check -p <crates...> --lib --bins`，
 *        否则降级为 `invoke-rust-target.mjs check check -p pony-agent-core --lib`（等价 `check:fast`）。
 *        所有 Rust 命令均带 `PONY_BUILD_LANE_NONBLOCKING=1`，遇锁被占或主机高负载（exit 75）时打印告警并 exit 0，
 *        绝不卡死 `git push`；真实编译错误则阻断推送。
 *        （注：Windows 上 `invoke-rust-target.mjs` 默认不经 `cargo-lane.sh`，除非显式设 `PONY_BUILD_LANE=1`。）
 */
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath, pathToFileURL } from "node:url";
import { classifyFiles } from "./ci-scope.mjs";

export const NON_BLOCKING_BUSY_EXIT = 75;
export const MAX_TARGETED_CRATES = 4;

const ZERO_SHA_RE = /^0+$/;
const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export function parsePushRefs(stdinText) {
  const lines = String(stdinText ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);

  if (lines.length === 0) {
    return { refs: [], malformed: false };
  }

  const refs = [];
  for (const line of lines) {
    const parts = line.split(/\s+/);
    if (parts.length < 4) {
      return { refs, malformed: true, rawLine: line };
    }
    const [localRef, localSha, remoteRef, remoteSha] = parts;
    refs.push({ localRef, localSha, remoteRef, remoteSha });
  }
  return { refs, malformed: false };
}

export function isSkippableRef(ref) {
  if (ZERO_SHA_RE.test(ref.localSha)) return true;
  if (ref.localRef.startsWith("refs/tags/") || ref.remoteRef.startsWith("refs/tags/")) {
    return true;
  }
  return false;
}

export function defaultReadPackageName(cargoTomlPath) {
  try {
    const text = fs.readFileSync(cargoTomlPath, "utf8");
    const pkgSection = text.match(/\[package\]([\s\S]*?)(?:\n\[|$)/);
    if (!pkgSection) return null;
    const nameMatch = pkgSection[1].match(/^\s*name\s*=\s*"([^"]+)"/m);
    return nameMatch ? nameMatch[1] : null;
  } catch {
    return null;
  }
}

/**
 * 将触发 Rust 检查的变更文件路径映射为受影响 crate 列表。
 * 若存在根 Cargo.toml/Cargo.lock/全局脚本/docs/contracts/无 Cargo.toml 的子目录等无法归属有效 crate 的路径，
 * 返回 `{ fallbackToCheckFast: true, crates: [], hasTestsOnlyNotice: boolean }`。
 */
export function resolveRustTargets(files, repoRoot = REPO_ROOT, options = {}) {
  const { readPackageName = defaultReadPackageName } = options;
  const crates = new Set();
  let touchedIntegrationTests = false;

  for (const file of files) {
    // 仅检查真正触发 needs_rust 的路径，避免混合前端改动导致误降级。
    if (!classifyFiles([file]).needs_rust) continue;

    if (file.startsWith("src-tauri/")) {
      const pkg = readPackageName(path.join(repoRoot, "src-tauri", "Cargo.toml"));
      if (!pkg) return { fallbackToCheckFast: true, crates: [], touchedIntegrationTests };
      if (file.startsWith("src-tauri/tests/")) touchedIntegrationTests = true;
      crates.add(pkg);
      continue;
    }

    const crateMatch = file.match(/^crates\/([^/]+)\/(.+)$/);
    if (crateMatch) {
      const dirName = crateMatch[1];
      const subPath = crateMatch[2];
      const pkg = readPackageName(path.join(repoRoot, "crates", dirName, "Cargo.toml"));
      if (!pkg) return { fallbackToCheckFast: true, crates: [], touchedIntegrationTests };
      if (subPath.startsWith("tests/")) touchedIntegrationTests = true;
      crates.add(pkg);
      continue;
    }

    // 根 Cargo.toml / Cargo.lock / scripts/ / .github/ / docs/contracts/ / src/types/ 等全局面
    return { fallbackToCheckFast: true, crates: [], touchedIntegrationTests };
  }

  const list = [...crates].sort();
  if (list.length === 0 || list.length > MAX_TARGETED_CRATES) {
    return { fallbackToCheckFast: true, crates: list, touchedIntegrationTests };
  }
  return { fallbackToCheckFast: false, crates: list, touchedIntegrationTests };
}

function defaultGitExec(args, repoRoot) {
  return execFileSync("git", args, {
    cwd: repoRoot,
    encoding: "utf8",
    stdio: ["pipe", "pipe", "pipe"],
  });
}

export function collectChangedFiles(refs, options = {}) {
  const { repoRoot = REPO_ROOT, gitExec = defaultGitExec } = options;
  const activeRefs = refs.filter((r) => !isSkippableRef(r));

  if (activeRefs.length === 0) {
    return { skipAll: true, degraded: false, degradeReason: "", files: [] };
  }

  const changed = new Set();
  for (const ref of activeRefs) {
    let baseSha = "";
    if (!ZERO_SHA_RE.test(ref.remoteSha)) {
      baseSha = ref.remoteSha;
    } else {
      try {
        baseSha = gitExec(["merge-base", ref.localSha, "origin/main"], repoRoot).trim();
      } catch {
        return {
          skipAll: false,
          degraded: true,
          degradeReason: `git merge-base ${ref.localSha.slice(0, 8)} origin/main 失败（可能缺少 origin/main 或浅克隆）`,
          files: [],
        };
      }
      if (!baseSha) {
        return {
          skipAll: false,
          degraded: true,
          degradeReason: "merge-base 返回空基线",
          files: [],
        };
      }
    }

    try {
      const diffOut = gitExec(
        ["-c", "core.quotepath=false", "diff", "--name-only", "--no-renames", baseSha, ref.localSha],
        repoRoot,
      );
      for (const line of diffOut.split(/\r?\n/)) {
        const trimmed = line.trim();
        if (trimmed) changed.add(trimmed);
      }
    } catch {
      return {
        skipAll: false,
        degraded: true,
        degradeReason: `git diff ${baseSha.slice(0, 8)}..${ref.localSha.slice(0, 8)} 失败`,
        files: [],
      };
    }
  }

  return { skipAll: false, degraded: false, degradeReason: "", files: [...changed] };
}

function defaultRunCommand(cmd, args, options = {}) {
  const isWinCmd =
    (options.platform ?? process.platform) === "win32" &&
    (cmd.toLowerCase().endsWith(".cmd") || cmd.toLowerCase().endsWith(".bat") || cmd === "npm");
  const result = spawnSync(cmd, args, {
    cwd: options.cwd,
    env: options.env,
    stdio: "inherit",
    shell: isWinCmd,
  });
  if (result.error) {
    console.error(`[pre-push] 启动命令失败（${cmd}）：${result.error.message}`);
    return 1;
  }
  return result.status ?? 1;
}

export function runPrePushCheck(stdinText, options = {}) {
  const {
    repoRoot = REPO_ROOT,
    env = process.env,
    platform = process.platform,
    existsSync = fs.existsSync,
    readPackageName = defaultReadPackageName,
    gitExec = defaultGitExec,
    runCommand = defaultRunCommand,
    log = (msg) => console.log(msg),
    warn = (msg) => console.error(msg),
  } = options;

  const npmCmd = platform === "win32" ? "npm.cmd" : "npm";
  const parsed = parsePushRefs(stdinText);

  let degraded = false;
  let degradeReason = "";
  let files = [];

  if (parsed.malformed) {
    degraded = true;
    degradeReason = `pre-push stdin 格式异常（${parsed.rawLine}）`;
  } else if (parsed.refs.length === 0) {
    log("[pre-push] 无待推送 ref，直接放行。");
    return 0;
  } else {
    const diffResult = collectChangedFiles(parsed.refs, { repoRoot, gitExec });
    if (diffResult.skipAll) {
      log("[pre-push] 仅包含删除或 Tag 推送，直接放行。");
      return 0;
    }
    degraded = diffResult.degraded;
    degradeReason = diffResult.degradeReason;
    files = diffResult.files;
  }

  let needFrontend = false;
  let needRust = false;
  let rustFallback = false;
  let rustCrates = [];
  let touchedIntegrationTests = false;

  if (degraded) {
    warn(`[pre-push] 告警：无法解析变更基线（${degradeReason}），按 fail-safe 策略降级执行增量检查（绝不静默当纯文档放行）。`);
    needFrontend = true;
    needRust = true;
    rustFallback = true;
  } else {
    const scope = classifyFiles(files);
    if (!scope.needs_frontend && !scope.needs_rust) {
      log(`[pre-push] 纯文档/空变更（${scope.scope_reason}），直接放行。`);
      return 0;
    }
    needFrontend = scope.needs_frontend;
    needRust = scope.needs_rust;
    if (needRust) {
      const targets = resolveRustTargets(files, repoRoot, { readPackageName });
      rustFallback = targets.fallbackToCheckFast;
      rustCrates = targets.crates;
      touchedIntegrationTests = targets.touchedIntegrationTests;
    }
  }

  // 1. 前端增量类型检查
  if (needFrontend) {
    const nodeModulesPath = path.join(repoRoot, "node_modules");
    if (!existsSync(nodeModulesPath)) {
      log("[pre-push] 本工作区无 node_modules，跳过前端增量类型检查（CI verify 仍会执行）。");
      log(`[pre-push] 需要本地反馈时建软链：ln -s ~/pony-agent/node_modules "${nodeModulesPath}"`);
    } else {
      const rc = runCommand(npmCmd, ["run", "typecheck"], { cwd: repoRoot, env, platform });
      if (rc !== 0) return rc;
    }
  }

  // 2. Rust 非阻塞增量检查
  if (needRust) {
    if (env.PONY_SKIP_PUSH_RUST_CHECK === "1") {
      log("[pre-push] 已设置 PONY_SKIP_PUSH_RUST_CHECK=1，跳过本地 Rust 增量检查（CI verify 仍会全量校验）。");
      return 0;
    }

    const targetCheckPath = path.join(repoRoot, "target-check");
    if (!existsSync(targetCheckPath)) {
      log("[pre-push] 冷 worktree（无 target-check），跳过本地 Rust 检查（CI verify 仍会全量校验）。");
      return 0;
    }

    const rustEnv = { ...env, PONY_BUILD_LANE_NONBLOCKING: "1" };
    const invokeScript = path.join(repoRoot, "scripts", "invoke-rust-target.mjs");
    let rc = 0;
    if (rustFallback) {
      log("[pre-push] Rust 变更涉及全局/多 crate 或基线降级，执行非阻塞 check:fast（pony-agent-core --lib）…");
      rc = runCommand(
        process.execPath,
        [invokeScript, "check", "check", "-p", "pony-agent-core", "--lib"],
        { cwd: repoRoot, env: rustEnv, platform },
      );
    } else {
      const pkgArgs = rustCrates.flatMap((crate) => ["-p", crate]);
      log(`[pre-push] Rust 增量检查受影响 crate（${rustCrates.join(", ")}，--lib --bins）…`);
      if (touchedIntegrationTests) {
        log("[pre-push] 提示：检测到 tests/ 变更；L2 仅覆盖 --lib --bins 以守住 15s 预算，集成测试由 CI verify 校验。");
      }
      rc = runCommand(
        process.execPath,
        [invokeScript, "check", "check", ...pkgArgs, "--lib", "--bins"],
        { cwd: repoRoot, env: rustEnv, platform },
      );
    }

    if (rc === NON_BLOCKING_BUSY_EXIT) {
      warn("[pre-push] 告警：构建锁被其他 cargo 任务占用或主机高负载（exit 75），本次跳过本地 Rust 检查不阻断推送（CI verify 仍会全量校验）。");
      return 0;
    }
    if (rc !== 0) return rc;
  }

  return 0;
}

function isDirectInvocation() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    const entryUrl = pathToFileURL(fs.realpathSync(entry)).href;
    const selfUrl = pathToFileURL(fs.realpathSync(fileURLToPath(import.meta.url))).href;
    return process.platform === "win32"
      ? entryUrl.toLowerCase() === selfUrl.toLowerCase()
      : entryUrl === selfUrl;
  } catch {
    return false;
  }
}

if (isDirectInvocation()) {
  const stdinText = fs.readFileSync(0, "utf8");
  const code = runPrePushCheck(stdinText);
  process.exit(code);
}

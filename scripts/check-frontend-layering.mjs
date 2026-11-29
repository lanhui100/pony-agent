#!/usr/bin/env node
/**
 * check-frontend-layering.mjs —— 前端分层边界与防倒置门禁
 *
 * 契约真源：.agents/notes/proposed/architecture/2026-11-28-frontend-layering-and-design-system-convergence.md
 * 职责：
 *   1. 禁止 src/lib/ 导入 @/stores（防止工具层与状态层环依赖）。
 *   2. 禁止 src/ 生产代码新增 .agents/ 反向导入（仅存量 V10 冻结测试绑定的 2 处放行，不可扩散）。
 *   3. 棘轮看守 src/components/ 直接从 @/lib/tauri 导入 safeInvoke/safeListen 的业务组件清单（禁止新增绕过 Store 的直调 IPC）。
 *
 * 用法：
 *   node scripts/check-frontend-layering.mjs [--root <dir>]
 */
import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const EXTS = new Set([".ts", ".tsx", ".vue", ".css"]);

// 存量豁免（绑定既有工单，严禁新增）
const ALLOWED_AGENTS_IMPORTS = new Set([
  "src/lib/useStreamingPresentationState.ts", // B1795831358893 / V10 pds-integration-parity 冻结
  "src/lib/useTimelineAutoScroll.ts",         // B1795831358893 / V10 pds-integration-parity 冻结
]);

const ALLOWED_COMPONENT_DIRECT_IPC = new Set([
  "src/components/GoalBar.vue",
  "src/components/HomeWorkspace.vue",
  "src/components/ModelMonitorPage.vue",
  "src/components/ask/PermissionElevationCard.vue",
  "src/components/config/ConfigGeneralSection.vue",
  "src/components/telemetry/TelemetryPage.vue",
]);

function walk(dir, out) {
  if (!fs.existsSync(dir)) return;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) {
      walk(full, out);
    } else if (EXTS.has(path.extname(ent.name))) {
      out.push(full);
    }
  }
}

export function checkFrontendLayering(repoRoot) {
  const srcRoot = path.join(repoRoot, "src");
  if (!fs.existsSync(srcRoot)) {
    return { ok: false, violations: [`缺少 src/ 目录: ${srcRoot}`], scanned: 0 };
  }

  const files = [];
  walk(srcRoot, files);
  const violations = [];

  for (const f of files) {
    const rel = path.relative(repoRoot, f).replace(/\\/g, "/");
    const lines = fs.readFileSync(f, "utf8").split(/\r?\n/);

    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const trimmed = line.trim();
      const isImportLine = /^(import|export)\b|@import\b/.test(trimmed);

      // 1. src/lib/ 严禁导入 @/stores
      if (rel.startsWith("src/lib/") && isImportLine && /["']@\/stores/.test(line)) {
        violations.push(`${rel}:${i + 1}: src/lib/ 禁止导入 @/stores（分层倒置）`);
      }

      // 2. src/ 严禁新增 .agents/ 导入
      if (isImportLine && /\.agents\//.test(line) && !ALLOWED_AGENTS_IMPORTS.has(rel)) {
        violations.push(`${rel}:${i + 1}: 禁止前端生产代码导入 .agents/ 目录`);
      }

      // 3. src/components/ 禁止新增直接导入 safeInvoke/safeListen
      if (
        rel.startsWith("src/components/") &&
        isImportLine &&
        /@\/lib\/tauri/.test(line) &&
        /\b(safeInvoke|safeListen)\b/.test(line) &&
        !ALLOWED_COMPONENT_DIRECT_IPC.has(rel)
      ) {
        violations.push(`${rel}:${i + 1}: 组件禁止新增绕过 Store 的 safeInvoke/safeListen 直调`);
      }
    }
  }

  return { ok: violations.length === 0, violations, scanned: files.length };
}

function main() {
  const args = process.argv.slice(2);
  let repoRoot = process.cwd();
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--root" && args[i + 1]) {
      repoRoot = path.resolve(args[++i]);
    } else if (args[i] === "-h" || args[i] === "--help") {
      console.log("用法：node scripts/check-frontend-layering.mjs [--root <dir>]");
      process.exit(0);
    } else {
      console.error(`[frontend-layering] 未知参数：${args[i]}`);
      process.exit(2);
    }
  }

  const res = checkFrontendLayering(repoRoot);
  if (!res.ok) {
    for (const v of res.violations) {
      console.error(`[frontend-layering] FAIL ${v}`);
    }
    process.exit(1);
  }
  console.log(`[frontend-layering] PASS（扫描 ${res.scanned} 个前端源文件，0 新增分层违规）`);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main();
}

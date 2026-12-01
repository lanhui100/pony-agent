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
import { fileURLToPath, pathToFileURL } from "node:url";
import ts from "typescript";

const EXTS = new Set([".ts", ".tsx", ".vue", ".css"]);

// 存量豁免（绑定既有工单，严禁新增）
const ALLOWED_AGENTS_IMPORTS = new Set([
  "src/lib/useStreamingPresentationState.ts", // B1795831358893 / V10 pds-integration-parity 冻结
  "src/lib/useTimelineAutoScroll.ts",         // B1795831358893 / V10 pds-integration-parity 冻结
]);

const ALLOWED_COMPONENT_DIRECT_IPC = new Set([
  "src/components/GoalBar.vue",
  "src/components/ModelMonitorPage.vue",
  "src/components/ask/PermissionElevationCard.vue",
  "src/components/config/ConfigGeneralSection.vue",
  "src/components/telemetry/TelemetryPage.vue",
]);

const FORBIDDEN_IPC_NAMES = new Set(["safeInvoke", "safeListen"]);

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

function normalizeSpecifier(specifier, fileRel) {
  if (specifier.startsWith("@/")) {
    return "src/" + specifier.slice(2);
  }
  if (specifier.startsWith(".")) {
    const joined = path.posix.normalize(path.posix.join(path.posix.dirname(fileRel), specifier));
    return joined;
  }
  return specifier;
}

function isTauriModule(normalized, raw) {
  return (
    raw === "@/lib/tauri" ||
    normalized === "src/lib/tauri" ||
    normalized === "src/lib/tauri.ts" ||
    normalized.startsWith("src/lib/tauri/")
  );
}

function isStoresModule(normalized, raw) {
  return (
    raw === "@/stores" ||
    raw.startsWith("@/stores/") ||
    normalized === "src/stores" ||
    normalized.startsWith("src/stores/")
  );
}

function isAgentsModule(normalized, raw) {
  return raw.includes(".agents/") || normalized.includes(".agents/");
}

function extractVueScripts(source) {
  const blocks = [];
  const regex = /<script\b[^>]*>([\s\S]*?)<\/script>/gi;
  let match;
  while ((match = regex.exec(source)) !== null) {
    const prefix = source.slice(0, match.index + match[0].indexOf(">") + 1);
    const startLine = prefix.split(/\r?\n/).length;
    blocks.push({ code: match[1], startLine });
  }
  return blocks;
}

function inspectScriptBlock(code, startLineOffset, rel, violations) {
  const sf = ts.createSourceFile(rel, code, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

  function lineOf(node) {
    return sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + startLineOffset;
  }

  function checkSpecifier(rawSpec, line, importedNames, isNamespaceOrDynamic) {
    const normalized = normalizeSpecifier(rawSpec, rel);

    // 1. src/lib/ 严禁导入 @/stores
    if (rel.startsWith("src/lib/") && isStoresModule(normalized, rawSpec)) {
      violations.push(`${rel}:${line}: src/lib/ 禁止导入 @/stores（分层倒置）`);
    }

    // 2. src/ 严禁新增 .agents/ 导入
    if (isAgentsModule(normalized, rawSpec) && !ALLOWED_AGENTS_IMPORTS.has(rel)) {
      violations.push(`${rel}:${line}: 禁止前端生产代码导入 .agents/ 目录`);
    }

    // 3. src/components/ 禁止新增直接导入 safeInvoke/safeListen（含命名空间或动态导入 @/lib/tauri）
    if (
      rel.startsWith("src/components/") &&
      isTauriModule(normalized, rawSpec) &&
      !ALLOWED_COMPONENT_DIRECT_IPC.has(rel)
    ) {
      const touchesForbiddenIpc =
        isNamespaceOrDynamic || importedNames.some((name) => FORBIDDEN_IPC_NAMES.has(name));
      if (touchesForbiddenIpc) {
        violations.push(`${rel}:${line}: 组件禁止新增绕过 Store 的 safeInvoke/safeListen 直调`);
      }
    }
  }

  function visit(node) {
    if (ts.isImportDeclaration(node) && ts.isStringLiteral(node.moduleSpecifier)) {
      const names = [];
      let isNamespace = false;
      const clause = node.importClause;
      if (clause?.namedBindings) {
        if (ts.isNamespaceImport(clause.namedBindings)) {
          isNamespace = true;
        } else if (ts.isNamedImports(clause.namedBindings)) {
          for (const el of clause.namedBindings.elements) {
            names.push((el.propertyName ?? el.name).text);
          }
        }
      }
      checkSpecifier(node.moduleSpecifier.text, lineOf(node), names, isNamespace);
    } else if (
      ts.isExportDeclaration(node) &&
      node.moduleSpecifier &&
      ts.isStringLiteral(node.moduleSpecifier)
    ) {
      const names = [];
      let isStar = !node.exportClause;
      if (node.exportClause && ts.isNamedExports(node.exportClause)) {
        for (const el of node.exportClause.elements) {
          names.push((el.propertyName ?? el.name).text);
        }
      } else if (node.exportClause && ts.isNamespaceExport(node.exportClause)) {
        isStar = true;
      }
      checkSpecifier(node.moduleSpecifier.text, lineOf(node), names, isStar);
    } else if (
      ts.isCallExpression(node) &&
      node.expression.kind === ts.SyntaxKind.ImportKeyword &&
      node.arguments.length > 0 &&
      ts.isStringLiteralLike(node.arguments[0])
    ) {
      checkSpecifier(node.arguments[0].text, lineOf(node), [], true);
    }
    ts.forEachChild(node, visit);
  }

  visit(sf);
}

function inspectCss(content, rel, violations) {
  const regex = /@import\s+(?:url\(\s*)?["']([^"']+)["']\s*\)?/g;
  let match;
  while ((match = regex.exec(content)) !== null) {
    const rawSpec = match[1];
    const normalized = normalizeSpecifier(rawSpec, rel);
    const line = content.slice(0, match.index).split(/\r?\n/).length;
    if (isAgentsModule(normalized, rawSpec) && !ALLOWED_AGENTS_IMPORTS.has(rel)) {
      violations.push(`${rel}:${line}: 禁止前端生产代码导入 .agents/ 目录`);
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
    const content = fs.readFileSync(f, "utf8");
    const ext = path.extname(f);

    if (ext === ".css") {
      inspectCss(content, rel, violations);
    } else if (ext === ".vue") {
      for (const block of extractVueScripts(content)) {
        inspectScriptBlock(block.code, block.startLine, rel, violations);
      }
    } else {
      inspectScriptBlock(content, 1, rel, violations);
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
  main();
}

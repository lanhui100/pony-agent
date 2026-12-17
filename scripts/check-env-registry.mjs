#!/usr/bin/env node
/**
 * check-env-registry.mjs —— PONY_* 环境变量单一真源同步门禁
 *
 * 契约真源：docs/contracts/env-vars.json
 * 职责：扫描 crates/、src-tauri/、src/、scripts/ 中出现的所有 PONY_[A-Z0-9_]+ 环境变量标识符，
 *       凡未在 docs/contracts/env-vars.json 登记者一律 exit 1（fail-closed）。
 *
 * 用法：
 *   node scripts/check-env-registry.mjs [--root <dir>]
 */
import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const SCAN_ROOTS = ["crates", "src-tauri", "src", "scripts"];
const SCAN_EXTS = new Set([".rs", ".ts", ".vue", ".mjs", ".js", ".sh", ".ps1"]);
const SKIP_DIRS = new Set(["target", "node_modules", ".git", "dist", "coverage"]);
const ENV_RE = /\bPONY_[A-Z0-9_]+\b/g;

function walk(dir, out) {
  if (!fs.existsSync(dir)) return;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    if (SKIP_DIRS.has(ent.name)) continue;
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) {
      walk(full, out);
    } else if (SCAN_EXTS.has(path.extname(ent.name))) {
      out.push(full);
    }
  }
}

export function checkEnvRegistry(repoRoot) {
  const regPath = path.join(repoRoot, "docs/contracts/env-vars.json");
  if (!fs.existsSync(regPath)) {
    return { ok: false, unregistered: [], error: `缺少环境变量清单：${regPath}` };
  }
  const reg = JSON.parse(fs.readFileSync(regPath, "utf8"));
  const known = new Set(Object.keys(reg.variables || {}));

  const files = [];
  for (const r of SCAN_ROOTS) {
    walk(path.join(repoRoot, r), files);
  }

  const found = new Map();
  for (const f of files) {
    const rel = path.relative(repoRoot, f).replace(/\\/g, "/");
    // 跳过本门禁的 spec 负样本文件
    if (rel === "scripts/check-env-registry.spec.mjs") continue;
    const txt = fs.readFileSync(f, "utf8");
    for (const m of txt.matchAll(ENV_RE)) {
      const name = m[0];
      if (!found.has(name)) found.set(name, []);
      const list = found.get(name);
      if (list.length < 3 && !list.includes(rel)) list.push(rel);
    }
  }

  const unregistered = [];
  for (const [name, locs] of [...found.entries()].sort()) {
    if (!known.has(name)) {
      unregistered.push({ name, locs });
    }
  }

  return {
    ok: unregistered.length === 0,
    unregistered,
    foundCount: found.size,
    registeredCount: known.size,
  };
}

function main() {
  const args = process.argv.slice(2);
  let repoRoot = process.cwd();
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--root" && args[i + 1]) {
      repoRoot = path.resolve(args[++i]);
    } else if (args[i] === "-h" || args[i] === "--help") {
      console.log("用法：node scripts/check-env-registry.mjs [--root <dir>]");
      process.exit(0);
    } else {
      console.error(`[env-registry] 未知参数：${args[i]}`);
      process.exit(2);
    }
  }

  const res = checkEnvRegistry(repoRoot);
  if (res.error) {
    console.error(`[env-registry] FAIL ${res.error}`);
    process.exit(1);
  }
  if (!res.ok) {
    for (const item of res.unregistered) {
      console.error(`[env-registry] FAIL 未登记环境变量 ${item.name}（示例位置：${item.locs.join(", ")}）→ 请补录到 docs/contracts/env-vars.json`);
    }
    process.exit(1);
  }
  console.log(
    `[env-registry] PASS（扫描发现 ${res.foundCount} 个 PONY_* 变量，清单已登记 ${res.registeredCount} 个，0 未登记新增）`,
  );
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main();
}

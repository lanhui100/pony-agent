#!/usr/bin/env node
// wave-p5 · 退役 ponycli 兼容壳静态扫描器（C-P5-9）。
// 纯 Node ESM，零外部依赖，只 import node:*；不联网、不做动态求值。
// 用法：node scripts/ponycli-retirement.spec.mjs [--root <dir>] [--verbose]
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, "..");
const HIT_RE = /ponycli/i;

// 默认豁免表（最小化）：仅负向断言/防回归、扫描器与对抗套件自身、用户数据保护、
// 历史说明文档。每项只按行内容谓词豁免具体行，禁止整文件豁免。
export const EXEMPTIONS = [
  { file: "scripts/install-script.spec.sh", contains: "ponycli" },
  { file: "scripts/install-script-adversarial.spec.sh", contains: "ponycli" },
  { file: "scripts/ponycli-retirement.spec.mjs", contains: "ponycli" },
  { file: "scripts/ponycli-retirement-adversarial.spec.mjs", contains: "ponycli" },
  { file: "crates/pony-tui/tests/p4_install_docs_contract.rs", contains: "ponycli" },
  { file: "crates/pony-tui/tests/p5_ponycli_retired.rs", contains: "ponycli" },
  { file: "crates/pony-tui/tests/single_binary_entry.rs", contains: "ponycli" },
  { file: "crates/pony-tui/tests/single_binary_entry_adversarial.rs", contains: "ponycli" },
  { file: "crates/pony-tui/tests/p2_hint_reanchor.rs", contains: "ponycli" },
  { file: "package.json", contains: "ponycli-retirement:selftest" },
  { file: "package.json", contains: "ponycli-retirement-adversarial:selftest" },
  { file: "package.json", contains: "ponycli-retirement.spec.mjs" },
  { file: "package.json", contains: "ponycli-retirement-adversarial.spec.mjs" },
  { file: "docs/contracts/env-vars.json", contains: "p5_ponycli_retired.rs" },
  { file: ".github/workflows/ponygo-governance.yml", contains: "ponycli-retirement:selftest" },
  { file: ".github/workflows/ponygo-governance.yml", contains: "ponycli-retirement-adversarial:selftest" },
];

function parseArgs(argv) {
  const opts = { root: REPO_ROOT, explicitRoot: false, verbose: false };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--root") {
      const next = argv[i + 1];
      if (!next) throw new Error("--root 缺少目录参数");
      opts.root = path.resolve(next);
      opts.explicitRoot = true;
      i++;
    } else if (arg === "--verbose") {
      opts.verbose = true;
    } else {
      throw new Error(`未知参数: ${arg}`);
    }
  }
  return opts;
}

function existsFile(abs) {
  try {
    return fs.statSync(abs).isFile();
  } catch {
    return false;
  }
}

function readLines(abs) {
  let raw = "";
  try {
    raw = fs.readFileSync(abs, "utf8");
  } catch {
    return [];
  }
  return raw.split(/\r?\n/).map((text, idx) => ({ n: idx + 1, text }));
}

function readTextSafe(root, rel) {
  const abs = path.join(root, rel);
  if (!existsFile(abs)) return null;
  try {
    return fs.readFileSync(abs, "utf8");
  } catch {
    return null;
  }
}

function walkFiles(root, relDir, exts, out) {
  const abs = path.join(root, relDir);
  let entries;
  try {
    entries = fs.readdirSync(abs, { withFileTypes: true });
  } catch {
    return;
  }
  entries.sort((a, b) => a.name.localeCompare(b.name));
  for (const ent of entries) {
    if (ent.name === "target" || ent.name === "node_modules" || ent.name === ".git") continue;
    const rel = relDir ? `${relDir}/${ent.name}` : ent.name;
    if (ent.isDirectory()) {
      walkFiles(root, rel, exts, out);
    } else if (ent.isFile() && exts.includes(path.extname(ent.name))) {
      out.push(rel);
    }
  }
}

function collectScanFiles(root) {
  const files = [];
  const add = (rel) => {
    if (existsFile(path.join(root, rel))) files.push(rel);
  };
  add("package.json");
  let wfEntries = [];
  try {
    wfEntries = fs.readdirSync(path.join(root, ".github/workflows"));
  } catch {
    wfEntries = [];
  }
  for (const name of wfEntries.sort()) {
    if (name.endsWith(".yml") || name.endsWith(".yaml")) add(`.github/workflows/${name}`);
  }
  walkFiles(root, "scripts", [".mjs", ".sh", ".py"], files);
  add("scripts/eval/README.md");
  walkFiles(root, "crates", [".rs", ".toml"], files);
  let crateEntries = [];
  try {
    crateEntries = fs.readdirSync(path.join(root, "crates"));
  } catch {
    crateEntries = [];
  }
  for (const name of crateEntries.sort()) add(`crates/${name}/README.md`);
  walkFiles(root, "tests", [".sh", ".mjs", ".ts"], files);
  add("docs/contracts/env-vars.json");
  add("docs/architecture/extension-points.md");
  add("Cargo.toml");
  add("src-tauri/Cargo.toml");
  walkFiles(root, "src", [".ts", ".vue", ".js", ".mjs", ".json"], files);
  return new Set(files);
}

function loadEnvExemptions() {
  const envPath = process.env.PONYCLI_RETIREMENT_EXEMPTIONS;
  if (!envPath) return { entries: [], errors: [] };
  let raw;
  try {
    raw = JSON.parse(fs.readFileSync(envPath, "utf8"));
  } catch (err) {
    return { entries: [], errors: [`[豁免非法] 无法读取/解析环境豁免清单（fail-closed）：${envPath}：${err.message}`] };
  }
  const list = Array.isArray(raw) ? raw : Array.isArray(raw && raw.exemptions) ? raw.exemptions : null;
  if (!list) {
    return { entries: [], errors: [`[豁免非法] 环境豁免清单须为数组或 {exemptions:[...]}：${envPath}`] };
  }
  return { entries: list, errors: [] };
}

function normalizeEntry(raw, origin) {
  if (!raw || typeof raw !== "object") return { error: `非法豁免项（非对象，来源 ${origin}）` };
  const file = typeof raw.file === "string" ? raw.file : typeof raw.path === "string" ? raw.path : null;
  if (!file) return { error: `非法豁免项（缺少 file/path，来源 ${origin}）` };
  const normFile = file.split(path.sep).join("/").replace(/^\.\//, "");
  const line = Number.isInteger(raw.line) && raw.line > 0 ? raw.line : null;
  const rawNeedle = typeof raw.contains === "string" ? raw.contains : typeof raw.text === "string" ? raw.text : "";
  const needle = rawNeedle.length > 0 ? rawNeedle.toLowerCase() : null;
  if (!line && !needle) {
    return { error: `非法豁免项（缺少行内容谓词，禁止整文件豁免）：${normFile}（来源 ${origin}）` };
  }
  return { file: normFile, line, needle, origin };
}

function lineMatches(entry, text, lineNumber) {
  if (entry.line !== null) return lineNumber === entry.line;
  return entry.needle ? text.toLowerCase().includes(entry.needle) : false;
}

function stripNeedleCI(text, needle) {
  const lower = text.toLowerCase();
  let out = "";
  let i = 0;
  while (true) {
    const idx = lower.indexOf(needle, i);
    if (idx < 0) { out += text.slice(i); return out; }
    out += text.slice(i, idx);
    i = idx + needle.length;
  }
}

// 豁免只消掉该豁免项自身命中的子串；同一行剩余内容若仍含 ponycli 则照样违规
// （防止把活跃调用与豁免词拼在同一行夹带过关）。
function stripExemptNeedles(rel, text, lineNumber, entries) {
  let residue = text;
  for (const e of entries) {
    if (e.file !== rel || !e.needle) continue;
    if (e.line !== null && e.line !== lineNumber) continue;
    if (!text.toLowerCase().includes(e.needle)) continue;
    residue = stripNeedleCI(residue, e.needle);
  }
  return residue;
}

function lineHasUnexemptHit(rel, text, lineNumber, entries) {
  if (!HIT_RE.test(text)) return false;
  return HIT_RE.test(stripExemptNeedles(rel, text, lineNumber, entries));
}

function evaluateExemptions(root, scanSet, isDefaultRoot, rawEnvEntries, initialErrors) {
  const violations = [...initialErrors];
  const allowedFiles = new Set(EXEMPTIONS.map((e) => e.file));
  const entries = [];
  for (const raw of EXEMPTIONS) {
    const e = normalizeEntry(raw, "内置豁免");
    if (e.error) violations.push(`[豁免非法] ${e.error}`);
    else entries.push({ ...e, builtin: true });
  }
  for (const raw of rawEnvEntries) {
    const e = normalizeEntry(raw, "环境豁免");
    if (e.error) violations.push(`[豁免非法] ${e.error}`);
    else entries.push({ ...e, builtin: false });
  }
  const active = [];
  for (const e of entries) {
    const abs = path.join(root, e.file);
    const exists = existsFile(abs);
    const inFace = scanSet.has(e.file);
    const allowed = allowedFiles.has(e.file);
    if (exists && inFace && !allowed) {
      violations.push(`[豁免滥用] ${e.file}: 非豁免允许类活跃文件不得豁免（来源 ${e.origin}）`);
    }
    if (!exists) {
      if (!e.builtin) {
        violations.push(`[陈旧豁免] ${e.file}: 环境豁免目标文件不存在（来源 ${e.origin}）`);
      } else if (isDefaultRoot) {
        violations.push(`[陈旧豁免] ${e.file}: 内置豁免目标文件不存在`);
      }
      continue;
    }
    const lines = readLines(abs);
    let hits = 0;
    for (const { n, text } of lines) {
      if (lineMatches(e, text, n) && HIT_RE.test(text)) hits++;
    }
    if (hits === 0 && (!e.builtin || isDefaultRoot)) {
      const at = e.line ? `:${e.line}` : "";
      violations.push(`[陈旧豁免] ${e.file}${at}: 豁免未命中任何 ponycli 行（来源 ${e.origin}）`);
    }
    if (allowed) active.push(e);
  }
  return { violations, active };
}

function scanFace(root, scanSet, activeExemptions) {
  const violations = [];
  for (const rel of [...scanSet].sort()) {
    const lines = readLines(path.join(root, rel));
    for (const { n, text } of lines) {
      if (!lineHasUnexemptHit(rel, text, n, activeExemptions)) continue;
      violations.push(`${rel}:${n}: ${text.trim().slice(0, 240)}`);
    }
  }
  return violations;
}

function parseBinsList(src) {
  const lists = [];
  for (const line of src.split(/\r?\n/)) {
    const idx = line.indexOf("bins = [");
    if (idx < 0) continue;
    const rest = line.slice(idx + "bins = [".length);
    const end = rest.indexOf("]");
    if (end < 0) continue;
    const names = rest
      .slice(0, end)
      .split(",")
      .map((s) => s.trim().replace(/^["'`]|["'`]$/g, ""))
      .filter((s) => s.length > 0);
    lists.push(names);
  }
  return lists;
}

function readPackageJson(root) {
  const text = readTextSafe(root, "package.json");
  if (text === null) return null;
  try {
    return JSON.parse(text);
  } catch {
    return "INVALID";
  }
}

function checkHardRules(root, isDefaultRoot, violations) {
  // (a) pony-cli 纯 lib：无 [[bin]]/ponycli，且 src/main.rs 不存在
  const cliToml = readTextSafe(root, "crates/pony-cli/Cargo.toml");
  if (cliToml !== null) {
    if (cliToml.split(/\r?\n/).some((l) => l.trimStart().startsWith("[[bin]]"))) {
      violations.push("[硬规则 a] crates/pony-cli/Cargo.toml 仍含 [[bin]]");
    }
    if (HIT_RE.test(cliToml)) violations.push("[硬规则 a] crates/pony-cli/Cargo.toml 仍含 ponycli");
  }
  if (existsFile(path.join(root, "crates/pony-cli/src/main.rs"))) {
    violations.push("[硬规则 a] crates/pony-cli/src/main.rs 仍存在");
  }

  // (b) package.json 的 cli:build / cargo:check:release 不再构建 ponycli
  const pkg = readPackageJson(root);
  if (pkg === "INVALID") {
    violations.push("[硬规则 b] package.json 解析失败");
  } else if (pkg) {
    const scripts = pkg.scripts || {};
    const cliBuild = typeof scripts["cli:build"] === "string" ? scripts["cli:build"] : "";
    if (cliBuild.toLowerCase().includes("--bin ponycli")) {
      violations.push('[硬规则 b] package.json scripts["cli:build"] 仍含 --bin ponycli');
    }
    const releaseCheck = typeof scripts["cargo:check:release"] === "string" ? scripts["cargo:check:release"] : "";
    if (/-p\s+pony-cli\b/.test(releaseCheck) && /--bins\b/.test(releaseCheck)) {
      violations.push('[硬规则 b] package.json scripts["cargo:check:release"] 仍含 -p pony-cli ... --bins');
    }
  }

  // (c) pr-review.mjs 迁移到 pony
  const prReview = readTextSafe(root, "scripts/pr-review.mjs");
  if (prReview !== null) {
    if (HIT_RE.test(prReview)) violations.push("[硬规则 c] scripts/pr-review.mjs 仍含 ponycli/PONYCLI_BIN");
    if (!prReview.includes("PONY_BIN")) violations.push("[硬规则 c] scripts/pr-review.mjs 缺 PONY_BIN");
    if (!/["'`]pony["'`]/.test(prReview)) violations.push('[硬规则 c] scripts/pr-review.mjs 缺 "pony" 回退');
  }

  // (d) 工作流不得引用 ponycli（豁免仅剥离豁免子串，行内其余 ponycli 照样违规）
  let wf = [];
  try {
    wf = fs.readdirSync(path.join(root, ".github/workflows")).sort();
  } catch {
    wf = [];
  }
  const builtinExemptions = EXEMPTIONS.map((raw) => normalizeEntry(raw, "内置豁免")).filter((e) => !e.error);
  for (const name of wf) {
    if (!name.endsWith(".yml") && !name.endsWith(".yaml")) continue;
    const rel = `.github/workflows/${name}`;
    const text = readTextSafe(root, rel);
    if (text === null) continue;
    const lines = text.split(/\r?\n/);
    if (lines.some((line, idx) => lineHasUnexemptHit(rel, line, idx + 1, builtinExemptions))) {
      violations.push(`[硬规则 d] ${rel} 仍含 ponycli`);
    }
  }

  // (e) install-cli.mjs 默认 bins 仅 pony
  const installCli = readTextSafe(root, "scripts/install-cli.mjs");
  if (installCli !== null) {
    const lists = parseBinsList(installCli);
    const ok = lists.length > 0 && lists.every((names) => names.length === 1 && names[0] === "pony");
    if (!ok) {
      violations.push(`[硬规则 e] scripts/install-cli.mjs 默认 bins 非仅 pony：${JSON.stringify(lists)}`);
    }
  }

  // (f) 协议描述与扩展点表迁移到 pony
  const schema = readTextSafe(root, "crates/pony-protocol/src/tool_contract/schema.rs");
  if (schema !== null) {
    if (!schema.includes("pony acp --list")) {
      violations.push("[硬规则 f] schema.rs 缺 `pony acp --list`");
    }
    if (HIT_RE.test(schema)) violations.push("[硬规则 f] schema.rs 仍含 ponycli");
  }
  const genExt = readTextSafe(root, "scripts/gen-extension-points.mjs");
  if (genExt !== null && HIT_RE.test(genExt)) {
    violations.push("[硬规则 f] scripts/gen-extension-points.mjs 仍含 ponycli");
  }
  const extMd = readTextSafe(root, "docs/architecture/extension-points.md");
  if (extMd !== null && HIT_RE.test(extMd)) {
    violations.push("[硬规则 f] docs/architecture/extension-points.md 仍含 ponycli");
  }

  // (g) 测试夹具改 pony_bin
  const support = readTextSafe(root, "crates/pony-test-support/src/lib.rs");
  if (support !== null) {
    if (!support.includes("pub fn pony_bin(")) {
      violations.push("[硬规则 g] pony-test-support 缺 pub fn pony_bin(");
    }
    if (support.includes("ponycli_bin") || support.includes("CARGO_BIN_EXE_ponycli")) {
      violations.push("[硬规则 g] pony-test-support 仍含 ponycli_bin/CARGO_BIN_EXE_ponycli");
    }
  }

  // (h) 新 selftest 接入 package.json 与 verify（仅默认仓库根校验）
  if (!isDefaultRoot) {
    console.log("[ponycli-retirement] SKIP 硬规则 (h)（--root 夹具模式）");
  } else if (pkg && pkg !== "INVALID") {
    const scripts = pkg.scripts || {};
    const self = scripts["ponycli-retirement:selftest"];
    if (typeof self !== "string" || !self.includes("ponycli-retirement.spec.mjs")) {
      violations.push('[硬规则 h] package.json 缺 "ponycli-retirement:selftest"（指向本扫描器）');
    }
    const verify = typeof scripts.verify === "string" ? scripts.verify : "";
    if (!verify.includes("ponycli-retirement:selftest")) {
      violations.push('[硬规则 h] package.json "verify" 未引用 ponycli-retirement:selftest');
    }
    const adv = scripts["ponycli-retirement-adversarial:selftest"];
    if (typeof adv !== "string" || !adv.includes("ponycli-retirement-adversarial.spec.mjs")) {
      violations.push('[硬规则 h] package.json 缺 "ponycli-retirement-adversarial:selftest"（指向对抗套件）');
    }
    if (!verify.includes("ponycli-retirement-adversarial:selftest")) {
      violations.push('[硬规则 h] package.json "verify" 未引用 ponycli-retirement-adversarial:selftest');
    }
  }

  // (i) cargo metadata 无名为 ponycli 的 bin target（仅默认仓库根执行）
  if (!isDefaultRoot) {
    console.log("[ponycli-retirement] SKIP 硬规则 (i) cargo metadata（--root 夹具模式）");
  } else {
    const run = spawnSync("cargo", ["metadata", "--no-deps", "--format-version", "1"], {
      cwd: root,
      encoding: "utf8",
      timeout: 60000,
    });
    if (run.error || run.status !== 0) {
      violations.push(`[硬规则 i] cargo metadata 失败（exit=${run.status}，err=${run.error ? run.error.message : "无"}）`);
    } else {
      try {
        const meta = JSON.parse(run.stdout);
        const bad = [];
        for (const pkgMeta of meta.packages || []) {
          for (const target of pkgMeta.targets || []) {
            const kinds = target.kind || [];
            if (kinds.includes("bin") && String(target.name || "").toLowerCase() === "ponycli") {
              bad.push(`${pkgMeta.name}:${target.name}`);
            }
          }
        }
        if (bad.length > 0) {
          violations.push(`[硬规则 i] cargo metadata 仍含 ponycli bin target：${bad.join(", ")}`);
        }
      } catch (err) {
        violations.push(`[硬规则 i] cargo metadata 输出解析失败：${err.message}`);
      }
    }
  }
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`[ponycli-retirement] 参数错误：${err.message}`);
    process.exit(2);
  }
  const root = opts.root;
  if (!existsFile(path.join(root, "package.json")) && !fs.existsSync(path.join(root, "Cargo.toml"))) {
    console.error(`[ponycli-retirement] 扫描根既非仓库也非夹具：${root}`);
    process.exit(2);
  }
  const isDefaultRoot = !opts.explicitRoot || path.resolve(root) === path.resolve(REPO_ROOT);
  const scanSet = collectScanFiles(root);
  const envLoaded = loadEnvExemptions();
  const evaluated = evaluateExemptions(root, scanSet, isDefaultRoot, envLoaded.entries, envLoaded.errors);
  const violations = [
    ...evaluated.violations,
    ...scanFace(root, scanSet, evaluated.active),
  ];
  checkHardRules(root, isDefaultRoot, violations);
  if (violations.length > 0) {
    for (const v of violations) console.log(v);
    console.log(`[ponycli-retirement] FAIL：${violations.length} 条违规`);
    process.exit(1);
  }
  console.log("[ponycli-retirement] PASS");
  process.exit(0);
}

main();

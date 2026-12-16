#!/usr/bin/env node
/**
 * scripts/check-windows-test-guard.mjs —— Windows 门控测试机械守卫（ADR 2026-12-16 §5）。
 *
 * 职责：
 *   1. 扫描 `crates/*\/tests/**\/*.rs` 与 `src-tauri/tests/**\/*.rs` 中所有包含正向 Windows 门控
 *      （`cfg(windows)`、`cfg!(windows)`、`cfg(not(unix))`、`cfg(target_os = "windows")`、
 *      `cfg(target_family = "windows")`、`cfg(not(target_family = "unix"))`、`cfg_attr(windows, ...)` 非 ignore 项）
 *      的 Rust 测试文件（准确剥离注释、字符/字节字面量、普通/原始/C 字符串字面量）。
 *   2. 静态块结构识别并豁免纯空跳过桩：仅当文件内**全部** Windows 门控命中均为
 *      `#[cfg(not(unix))] { ... }` 且块内仅含 `let _ = <纯变量/引用/元组>;` 或 `return;` 时豁免
 *      （如 `session_log_wiring.rs:109`、`wave42_global_config.rs:1044`）。
 *   3. 解析 `.github/workflows/ci.yml` 的 `verify-win` job（合并 PowerShell `` ` `` 与 Bash `\` 多行续行，
 *      排除 `--lib`/`--doc`/`--bins`/`--bin`/`--examples`/`--benches` 非集成测试命令，
 *      对 `-E` 仅接受纯正向 `|` 并集且拒绝含 `not(`/ `-` / `&` / 多 `-E` 的表达式），
 *      验证每个必覆盖文件均被精确覆盖。
 *   4. 任一必覆盖文件未覆盖、或 `verify-win` 缺失/无测试命令时 fail-closed exit 1。
 */
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath, pathToFileURL } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

/**
 * 剥离 Rust 注释（//、嵌套 /* *\/）、字符/字节字面量（'a' / '"' / b'"' / '\x7f' / '\u{...}'，
 * 不误伤生命周期 'a / 'static）与普通/原始/C 字符串字面量（保留换行以维持精确行号，
 * 并保留 "windows" / "unix" 字面量以便识别 target_os / target_family）。
 */
export function stripRustCommentsAndStrings(src) {
  const out = [];
  const len = src.length;
  let i = 0;

  while (i < len) {
    const ch = src[i];
    const next = i + 1 < len ? src[i + 1] : "";

    // 1. 行注释 // ...
    if (ch === "/" && next === "/") {
      out.push(" ", " ");
      i += 2;
      while (i < len && src[i] !== "\n") {
        out.push(" ");
        i += 1;
      }
      continue;
    }

    // 2. 嵌套块注释 /* ... */
    if (ch === "/" && next === "*") {
      let depth = 1;
      out.push(" ", " ");
      i += 2;
      while (i < len && depth > 0) {
        if (src[i] === "/" && src[i + 1] === "*") {
          depth += 1;
          out.push(" ", " ");
          i += 2;
        } else if (src[i] === "*" && src[i + 1] === "/") {
          depth -= 1;
          out.push(" ", " ");
          i += 2;
        } else {
          out.push(src[i] === "\n" ? "\n" : " ");
          i += 1;
        }
      }
      continue;
    }

    // 3. 原始字符串 r#"..."# / br#"..."# / cr#"..."#
    if (
      (ch === "r" || ((ch === "b" || ch === "c") && next === "r")) &&
      (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]))
    ) {
      let j = ch === "r" ? i + 1 : i + 2;
      let hashes = 0;
      while (j < len && src[j] === "#") {
        hashes += 1;
        j += 1;
      }
      if (j < len && src[j] === '"') {
        const closeSeq = '"' + "#".repeat(hashes);
        const closeIdx = src.indexOf(closeSeq, j + 1);
        const end = closeIdx === -1 ? len : closeIdx + closeSeq.length;
        for (let m = i; m < end; m += 1) {
          out.push(src[m] === "\n" ? "\n" : " ");
        }
        i = end;
        continue;
      }
    }

    // 4. 字符/字节字面量：'a'、'"'、'\''、'\\'、'\x7f'、'\u{1F600}'、b'"' 等（不误伤生命周期 'a / 'static）
    if (
      ch === "'" ||
      (ch === "b" && next === "'" && (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1])))
    ) {
      const qStart = ch === "b" ? i + 1 : i;
      let end = -1;
      if (qStart + 1 < len && src[qStart + 1] === "\\") {
        // 转义字符字面量：找同一行内的闭合单引号
        let j = qStart + 2;
        if (j < len) j += 1; // 跳过被转义字符本身
        while (j < len && src[j] !== "'" && src[j] !== "\n") {
          j += 1;
        }
        if (j < len && src[j] === "'") {
          end = j + 1;
        }
      } else if (
        qStart + 2 < len &&
        src[qStart + 1] !== "'" &&
        src[qStart + 1] !== "\n" &&
        src[qStart + 2] === "'"
      ) {
        end = qStart + 3;
      }

      if (end !== -1) {
        for (let m = i; m < end; m += 1) {
          out.push(" ");
        }
        i = end;
        continue;
      }
    }

    // 5. 普通/字节/C 字符串 "..." / b"..." / c"..."
    if (
      ch === '"' ||
      ((ch === "b" || ch === "c") && next === '"' && (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1])))
    ) {
      const qStart = ch === '"' ? i : i + 1;
      let j = qStart + 1;
      while (j < len) {
        if (src[j] === "\\") {
          j += 2;
          continue;
        }
        if (src[j] === '"') {
          j += 1;
          break;
        }
        j += 1;
      }
      const literal = src.slice(i, j);
      if (literal === '"windows"' || literal === '"unix"') {
        out.push(literal);
      } else {
        for (let m = i; m < j; m += 1) {
          out.push(src[m] === "\n" ? "\n" : " ");
        }
      }
      i = j;
      continue;
    }

    out.push(ch);
    i += 1;
  }

  return out.join("");
}

function lineNumberAt(text, index) {
  let line = 1;
  for (let i = 0; i < index && i < text.length; i += 1) {
    if (text[i] === "\n") line += 1;
  }
  return line;
}

function findBalancedParen(text, openIndex) {
  let depth = 0;
  for (let i = openIndex; i < text.length; i += 1) {
    if (text[i] === "(") depth += 1;
    else if (text[i] === ")") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function findBalancedBrace(text, openIndex) {
  let depth = 0;
  for (let i = openIndex; i < text.length; i += 1) {
    if (text[i] === "{") depth += 1;
    else if (text[i] === "}") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function splitTopLevelCommas(expr) {
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < expr.length; i += 1) {
    if (expr[i] === "(") depth += 1;
    else if (expr[i] === ")") depth -= 1;
    else if (expr[i] === "," && depth === 0) {
      parts.push(expr.slice(start, i).trim());
      start = i + 1;
    }
  }
  parts.push(expr.slice(start).trim());
  return parts.filter(Boolean);
}

/**
 * 递归判定 cfg 谓词是否正向门控 Windows（正确处理 not(windows) 不误报，
 * 同时覆盖 windows / not(unix) / target_os = "windows" / target_family = "windows" / not(target_family = "unix")）。
 */
export function isWindowsPredicate(pred, negated = false) {
  const compact = pred.replace(/\s+/g, "");
  if (!compact) return false;

  if (compact.startsWith("not(") && compact.endsWith(")")) {
    const inner = compact.slice(4, -1);
    return isWindowsPredicate(inner, !negated);
  }
  if (
    (compact.startsWith("all(") || compact.startsWith("any(")) &&
    compact.endsWith(")")
  ) {
    const inner = compact.slice(4, -1);
    return splitTopLevelCommas(inner).some((sub) => isWindowsPredicate(sub, negated));
  }

  if (
    compact === "windows" ||
    compact === 'target_os="windows"' ||
    compact === 'target_family="windows"'
  ) {
    return !negated;
  }
  if (compact === "unix" || compact === 'target_family="unix"') {
    return negated;
  }
  return false;
}

function isPureNotUnixPredicate(pred) {
  const compact = pred.replace(/\s+/g, "");
  return compact === "not(unix)" || compact === 'not(target_family="unix")';
}

function isPureIgnoreAttr(attrText) {
  const compact = attrText.trim();
  return /^ignore(?:\s*=\s*"[^"]*"|\s*=\s*\s*)?$/.test(compact) || /^ignore\s*=\s*$/.test(compact);
}

/**
 * 判断 `#[cfg(not(unix))]` 后紧跟的 `{ ... }` 块是否为纯空跳过桩（无断言/无函数调用/无宏调用/无索引或解引用）。
 */
export function isNoOpBlockBody(body) {
  const trimmed = body.trim();
  if (trimmed === "") return true;

  const statements = trimmed
    .split(";")
    .map((s) => s.trim())
    .filter(Boolean);

  for (const stmt of statements) {
    if (stmt === "return" || stmt === "return ()") continue;

    const letDiscard = stmt.match(/^let\s+_\s*=\s*([\s\S]+)$/);
    if (!letDiscard) return false;

    const expr = letDiscard[1].trim();
    if (!expr) return false;
    // 禁止任何函数调用、宏调用、赋值、索引、解引用或控制流关键字
    if (/[A-Za-z0-9_]\s*\(/.test(expr)) return false;
    if (/\b(if|else|match|loop|while|for|unsafe|async|await|return)\b/.test(expr)) {
      return false;
    }
    if (!/^[A-Za-z0-9_&.,()\s]+$/.test(expr)) return false;
  }

  return true;
}

/**
 * 分析单个 Rust 源码文件的 Windows 门控出现情况。
 */
export function analyzeRustTestFile(sourceText) {
  const cleaned = stripRustCommentsAndStrings(sourceText);
  const hits = [];

  // 匹配 #[cfg(...)] / #![cfg(...)] / #[cfg_attr(...)] / #![cfg_attr(...)] 与 cfg!(...)
  const re = /(#!?\[\s*cfg_attr\s*\()|(#!?\[\s*cfg\s*\()|(\bcfg!\s*\()/g;
  let m;
  while ((m = re.exec(cleaned)) !== null) {
    const isCfgAttr = Boolean(m[1]);
    const isCfg = Boolean(m[2]);
    const openParenIdx = cleaned.indexOf("(", m.index);
    const closeParenIdx = findBalancedParen(cleaned, openParenIdx);
    if (closeParenIdx === -1) continue;

    const inner = cleaned.slice(openParenIdx + 1, closeParenIdx);
    let predicate = inner;

    if (isCfgAttr) {
      const parts = splitTopLevelCommas(inner);
      if (parts.length < 2) continue;
      predicate = parts[0];
      const attrs = parts.slice(1);
      // 跳过纯 `#[cfg_attr(windows, ignore)]` / `#[cfg_attr(windows, ignore = "...")]` 跳过标注
      if (attrs.every((a) => isPureIgnoreAttr(a))) continue;
    }

    if (!isWindowsPredicate(predicate)) continue;

    const line = lineNumberAt(cleaned, m.index);
    let exemptNoOp = false;

    if (isCfg && isPureNotUnixPredicate(predicate)) {
      const closeBracketIdx = cleaned.indexOf("]", closeParenIdx);
      if (closeBracketIdx !== -1) {
        let nextIdx = closeBracketIdx + 1;
        while (nextIdx < cleaned.length && /\s/.test(cleaned[nextIdx])) {
          nextIdx += 1;
        }
        if (cleaned[nextIdx] === "{") {
          const closeBraceIdx = findBalancedBrace(cleaned, nextIdx);
          if (closeBraceIdx !== -1) {
            const body = cleaned.slice(nextIdx + 1, closeBraceIdx);
            if (isNoOpBlockBody(body)) {
              exemptNoOp = true;
            }
          }
        }
      }
    }

    hits.push({
      kind: isCfgAttr ? "#[cfg_attr]" : isCfg ? "#[cfg]" : "cfg!",
      predicate: predicate.trim(),
      line,
      exemptNoOp,
    });
  }

  const requiresWindowsCoverage = hits.some((h) => !h.exemptNoOp);
  const exemptOnly = hits.length > 0 && !requiresWindowsCoverage;
  return { hits, requiresWindowsCoverage, exemptOnly };
}

function readPackageName(cargoTomlPath, fallback) {
  try {
    const text = fs.readFileSync(cargoTomlPath, "utf8");
    const section = text.match(/\[package\]([\s\S]*?)(?:\n\[|$)/);
    if (!section) return fallback;
    const match = section[1].match(/^\s*name\s*=\s*"([^"]+)"/m);
    return match ? match[1] : fallback;
  } catch {
    return fallback;
  }
}

function walkRsFiles(dir, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walkRsFiles(full, out);
    } else if (entry.isFile() && entry.name.endsWith(".rs")) {
      out.push(full);
    }
  }
  return out;
}

/**
 * 将相对仓库根路径的测试文件解析为 `{ pkg, target, modulePath, moduleName }`。
 * - `crates/<pkg>/tests/foo.rs` → `target="foo", modulePath=[]`
 * - `crates/<pkg>/tests/suite/main.rs` → `target="suite", modulePath=[]`
 * - `crates/<pkg>/tests/suite/sub/mod.rs` → `target="suite", modulePath=["sub"]`
 * - `crates/<pkg>/tests/suite/sub/bar.rs` → `target="suite", modulePath=["sub", "bar"]`
 */
export function parseTestFileIdentity(relPath, repoRoot = REPO_ROOT) {
  const norm = relPath.replace(/\\/g, "/");
  let pkg = "";
  let subPath = "";

  const crateMatch = norm.match(/^crates\/([^/]+)\/tests\/(.+)$/);
  if (crateMatch) {
    const dirName = crateMatch[1];
    pkg = readPackageName(path.join(repoRoot, "crates", dirName, "Cargo.toml"), dirName);
    subPath = crateMatch[2];
  } else {
    const tauriMatch = norm.match(/^src-tauri\/tests\/(.+)$/);
    if (!tauriMatch) return null;
    pkg = readPackageName(path.join(repoRoot, "src-tauri", "Cargo.toml"), "pony-agent");
    subPath = tauriMatch[1];
  }

  const parts = subPath.split("/");
  if (parts.length === 1) {
    return { pkg, target: parts[0].replace(/\.rs$/, ""), modulePath: [], moduleName: null };
  }

  const target = parts[0];
  const rest = parts.slice(1);
  const lastStem = rest[rest.length - 1].replace(/\.rs$/, "");
  let modulePath;

  if (rest.length === 1 && (lastStem === "main" || lastStem === "mod")) {
    modulePath = [];
  } else if (lastStem === "mod") {
    modulePath = rest.slice(0, -1);
  } else {
    modulePath = [...rest.slice(0, -1), lastStem];
  }

  return {
    pkg,
    target,
    modulePath,
    moduleName: modulePath.length > 0 ? modulePath.join("::") : null,
  };
}

/**
 * 合并 PowerShell（末尾反引号 `` ` ``）与 Bash（末尾反斜杠 `\`）多行续行。
 */
function joinContinuedLines(lines) {
  const logical = [];
  let buf = "";
  for (const rawLine of lines) {
    const trimmed = rawLine.trim();
    if (!buf && (!trimmed || trimmed.startsWith("#"))) {
      continue;
    }
    if (trimmed.endsWith("`") || trimmed.endsWith("\\")) {
      buf += (buf ? " " : "") + trimmed.slice(0, -1).trim();
    } else {
      buf += (buf ? " " : "") + trimmed;
      logical.push(buf);
      buf = "";
    }
  }
  if (buf) logical.push(buf);
  return logical;
}

/**
 * 严格解析 nextest `-E` 过滤表达式：仅接受纯正向 `|` 并集的 `test(<mod>::)` 列表；
 * 含任何否定/差集/交集运算符（`not(`、`!`、`-`、`&`、`~`）或多 `-E` 时 fail-closed 返回空集合。
 */
export function parsePositiveNextestFilterModules(filterExprs) {
  if (filterExprs.length !== 1) return new Set();
  const expr = filterExprs[0].trim();
  if (!expr) return new Set();

  // 拒绝否定、差集、交集等复杂表达式（fail-closed：不凭猜测放行）
  if (/[!&~-]/.test(expr) || /\bnot\s*\(/i.test(expr)) {
    return new Set();
  }

  const terms = expr.split("|").map((t) => t.trim()).filter(Boolean);
  if (terms.length === 0) return new Set();

  const modules = new Set();
  for (const term of terms) {
    const m = term.match(/^test\(\s*([A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)*)(?:::)?\s*\)$/);
    if (!m) return new Set();
    modules.add(m[1]);
  }
  return modules;
}

/**
 * 从 `.github/workflows/ci.yml` 的 `verify-win` job 提取所有 nextest/cargo test 覆盖规则。
 */
export function parseVerifyWinCommands(workflowYaml) {
  const lines = workflowYaml.split(/\r?\n/);
  let inVerifyWin = false;
  const winLines = [];

  for (const line of lines) {
    if (/^  verify-win:\s*(?:#.*)?$/.test(line)) {
      inVerifyWin = true;
      continue;
    }
    if (inVerifyWin && /^  [A-Za-z0-9_-]+:\s*(?:#.*)?$/.test(line)) {
      break;
    }
    if (inVerifyWin) {
      winLines.push(line);
    }
  }

  const logicalLines = joinContinuedLines(winLines);
  const commands = [];

  for (const cmdLine of logicalLines) {
    if (!/\b(nextest\s+run|cargo\s+test|invoke-rust-target\.mjs\s+test\s+(nextest\s+run|test))\b/.test(cmdLine)) {
      continue;
    }

    const packages = [];
    for (const m of cmdLine.matchAll(/(?:^|\s)(?:-p|--package)\s+([A-Za-z0-9_-]+)/g)) {
      packages.push(m[1]);
    }

    const tests = [];
    for (const m of cmdLine.matchAll(/(?:^|\s)--test\s+([A-Za-z0-9_-]+)/g)) {
      tests.push(m[1]);
    }

    // 排除仅针对非 tests/ 集成测试目标的命令（--lib / --doc / --bins / --bin / --examples / --example / --benches / --bench）
    const isNonIntegrationTargetOnly =
      tests.length === 0 &&
      /(?:^|\s)(?:--lib|--doc|--bins|--bin\s+\S+|--examples|--example\s+\S+|--benches|--bench\s+\S+)(?:\s|$)/.test(
        cmdLine,
      );

    const filterExprs = [];
    for (const fm of cmdLine.matchAll(/(?:^|\s)(?:-E|--filter-expr)\s+(['"])([\s\S]*?)\1/g)) {
      filterExprs.push(fm[2]);
    }

    const hasFilter = filterExprs.length > 0;
    const filterModules = hasFilter ? parsePositiveNextestFilterModules(filterExprs) : new Set();

    commands.push({
      raw: cmdLine,
      packages,
      isLibOnly: isNonIntegrationTargetOnly,
      isNonIntegrationTargetOnly,
      tests,
      hasFilter,
      filterModules,
    });
  }

  return { foundJob: inVerifyWin, commands };
}

export function isTestFileCoveredByWinCommands(identity, commands) {
  if (!identity) return false;
  const fullModPath = identity.modulePath ? identity.modulePath.join("::") : (identity.moduleName ?? "");

  for (const cmd of commands) {
    if (cmd.isNonIntegrationTargetOnly || cmd.isLibOnly) continue;
    if (!cmd.packages.includes(identity.pkg)) continue;

    // 1. 整包集成测试（如 `nextest run --profile ci -p pony-agent`）
    if (cmd.tests.length === 0 && !cmd.hasFilter) {
      return true;
    }

    // 2. 匹配指定 `--test <target>`
    if (cmd.tests.includes(identity.target)) {
      // 整套件无过滤（如 `--test tools_stop_suite --test p0_infra_foundation`）
      if (!cmd.hasFilter) return true;
      // 带 `-E` 过滤：仅当 modulePath 命中纯正向 `|` 集合中任一前缀模块（支持嵌套 sub::foo）
      if (fullModPath) {
        for (const filterMod of cmd.filterModules) {
          if (fullModPath === filterMod || fullModPath.startsWith(`${filterMod}::`)) {
            return true;
          }
        }
      }
    }
  }
  return false;
}

export function runWindowsTestGuard(options = {}) {
  const {
    repoRoot = REPO_ROOT,
    workflowPath = path.join(repoRoot, ".github", "workflows", "ci.yml"),
  } = options;

  if (!fs.existsSync(workflowPath)) {
    return {
      ok: false,
      error: `workflow 文件不存在：${workflowPath}`,
      required: [],
      exempted: [],
      uncovered: [],
    };
  }

  const workflowYaml = fs.readFileSync(workflowPath, "utf8");
  const { foundJob, commands } = parseVerifyWinCommands(workflowYaml);
  if (!foundJob) {
    return {
      ok: false,
      error: `在 ${workflowPath} 中未找到 verify-win job`,
      required: [],
      exempted: [],
      uncovered: [],
    };
  }
  if (commands.length === 0) {
    return {
      ok: false,
      error: `verify-win job 中未解析到任何测试命令（fail-closed）`,
      required: [],
      exempted: [],
      uncovered: [],
    };
  }

  const testFiles = [];
  const cratesDir = path.join(repoRoot, "crates");
  if (fs.existsSync(cratesDir)) {
    for (const entry of fs.readdirSync(cratesDir, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      walkRsFiles(path.join(cratesDir, entry.name, "tests"), testFiles);
    }
  }
  walkRsFiles(path.join(repoRoot, "src-tauri", "tests"), testFiles);
  testFiles.sort();

  const required = [];
  const exempted = [];
  const uncovered = [];

  for (const absPath of testFiles) {
    const relPath = path.relative(repoRoot, absPath).replace(/\\/g, "/");
    const src = fs.readFileSync(absPath, "utf8");
    const analysis = analyzeRustTestFile(src);

    if (analysis.hits.length === 0) continue;

    if (analysis.exemptOnly) {
      exempted.push({
        file: relPath,
        lines: analysis.hits.map((h) => h.line),
      });
      continue;
    }

    const identity = parseTestFileIdentity(relPath, repoRoot);
    const covered = isTestFileCoveredByWinCommands(identity, commands);
    const entry = {
      file: relPath,
      identity,
      lines: analysis.hits.filter((h) => !h.exemptNoOp).map((h) => h.line),
      covered,
    };
    required.push(entry);
    if (!covered) {
      uncovered.push(entry);
    }
  }

  return {
    ok: uncovered.length === 0,
    error: null,
    required,
    exempted,
    uncovered,
  };
}

function parseCliArgs(argv) {
  const out = { json: false, repoRoot: REPO_ROOT, workflowPath: null };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === "--json") out.json = true;
    else if (argv[i] === "--repo-root" && argv[i + 1]) {
      out.repoRoot = path.resolve(argv[i + 1]);
      i += 1;
    } else if (argv[i] === "--workflow" && argv[i + 1]) {
      out.workflowPath = path.resolve(argv[i + 1]);
      i += 1;
    }
  }
  return out;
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
  const args = parseCliArgs(process.argv.slice(2));
  const result = runWindowsTestGuard({
    repoRoot: args.repoRoot,
    workflowPath: args.workflowPath ?? path.join(args.repoRoot, ".github", "workflows", "ci.yml"),
  });

  if (args.json) {
    console.log(JSON.stringify(result, null, 2));
  } else if (result.error) {
    console.error(`FAIL: Windows test guard — ${result.error}`);
  } else if (!result.ok) {
    console.error(
      `FAIL: Windows test guard — 发现 ${result.uncovered.length} 个含非空 Windows 门控分支的测试文件未被 ci.yml verify-win 覆盖：`,
    );
    for (const item of result.uncovered) {
      console.error(
        `  - ${item.file} (lines: ${item.lines.join(", ")}) -> pkg=${item.identity?.pkg}, target=${item.identity?.target}, mod=${item.identity?.moduleName ?? "<root>"}`,
      );
    }
  } else {
    console.log(
      `PASS: Windows test guard (${result.required.length} required covered, ${result.exempted.length} no-op stubs exempted)`,
    );
  }

  process.exit(result.ok ? 0 : 1);
}

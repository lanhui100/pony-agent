#!/usr/bin/env node
/**
 * scripts/check-version-sync.spec.mjs
 *
 * 版本同步门禁的负样本自检（红蓝对抗 + 覆盖率断言）。
 *
 * 判据：
 *   P1   未改动副本 → 门禁 exit 0（干净状态不无脑红）
 *   N1   清单内 core crate 版本改歪          → 门禁 exit 非 0
 *   N2a  独立版本线 crate 等于声明锚点        → 门禁 exit 0（锚点比对真实生效）
 *   N2b  独立版本线 crate 从锚点改歪          → 门禁 exit 非 0（清单漏 crate 时必然漏报）
 *   N3   tauri 四处之一改歪                  → 门禁 exit 非 0
 *   N4   清单登记但磁盘不存在                → exit 1 + 可读报错，且不得未捕获异常崩溃
 *   N5a  independentVersionLines 条目未在 coreCargoFiles 登记 → exit 非 0 且点名
 *   N5b  independentVersionLines 锚点漂移     → exit 非 0
 *   C1   core crate 覆盖率：crates/ 实际 crate 数 == 门禁清单数，否则独立判失败
 *   C2   清单脱管防护：新增未登记 crate       → 门禁 exit 非 0
 *
 * 约束：不改动工作区任何真实文件；所有负样本在 os.tmpdir() 下的临时副本里做，跑完清理。
 * 不依赖网络，不跑 cargo。
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const gateRel = "scripts/check-version-sync.mjs";

const results = [];
let failed = false;

/**
 * 安全网：任何门禁状态下自检都必须跑完全部判据并打印汇总行，
 * 绝不允许未捕获异常提前终止（否则调用方拿不到「哪几条失败」）。
 * 必须在判据执行之前注册。
 */
function printSummaryAndExit() {
  console.log("");
  console.log(`[spec] 共 ${results.length} 条判据，失败 ${results.filter((r) => !r.ok).length} 条`);
  process.exit(failed ? 1 : 0);
}
process.on("uncaughtException", (err) => {
  console.log(`FAIL [spec] 自检自身发生未捕获异常：${err && err.stack ? err.stack : err}`);
  failed = true;
  printSummaryAndExit();
});
process.on("unhandledRejection", (reason) => {
  console.log(`FAIL [spec] 自检自身发生未处理 Promise 拒绝：${reason}`);
  failed = true;
  printSummaryAndExit();
});

function record(id, desc, expected, actualExit, ok) {
  results.push({ id, desc, expected, actualExit, ok });
  if (!ok) failed = true;
  console.log(
    `${ok ? "PASS" : "FAIL"} ${id} | ${desc} | 期望 ${expected} | 实测 exit=${actualExit}`,
  );
}

/** 复制仓库必要文件到临时目录，返回临时根路径。 */
function makeSandbox() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "version-sync-spec-"));
  const files = [
    gateRel,
    "package.json",
    ".version.json",
    "src-tauri/Cargo.toml",
    "src-tauri/tauri.conf.json",
  ];
  for (const rel of files) {
    const src = path.join(repoRoot, rel);
    const dst = path.join(tmp, rel);
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    fs.copyFileSync(src, dst);
  }
  const cratesDir = path.join(repoRoot, "crates");
  for (const name of fs.readdirSync(cratesDir)) {
    const src = path.join(cratesDir, name, "Cargo.toml");
    if (!fs.existsSync(src)) continue;
    const dst = path.join(tmp, "crates", name, "Cargo.toml");
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    fs.copyFileSync(src, dst);
  }
  return tmp;
}

function runGate(tmp) {
  const r = spawnSync(process.execPath, [path.join(tmp, gateRel)], {
    cwd: tmp,
    encoding: "utf8",
  });
  if (r.error) throw r.error;
  return { exit: r.status ?? 1, out: `${r.stdout || ""}${r.stderr || ""}` };
}

/** 改歪某个 Cargo.toml 的第一个 version 字段。 */
function skewCargoVersion(tmp, rel, nextVersion) {
  const p = path.join(tmp, rel);
  const raw = fs.readFileSync(p, "utf8");
  const re = /^version\s*=\s*"(\d+\.\d+\.\d+)"/m;
  if (!re.test(raw)) throw new Error(`spec: 未在 ${rel} 中找到 version 字段`);
  fs.writeFileSync(p, raw.replace(re, `version = "${nextVersion}"`), "utf8");
}

function skewJsonVersion(tmp, rel, nextVersion) {
  const p = path.join(tmp, rel);
  const obj = JSON.parse(fs.readFileSync(p, "utf8"));
  obj.version = nextVersion;
  fs.writeFileSync(p, `${JSON.stringify(obj, null, 2)}\n`, "utf8");
}

function withSandbox(fn) {
  const tmp = makeSandbox();
  try {
    return fn(tmp);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

/** 从副本里的门禁源码读出 independentVersionLines 中某个 crate 的声明锚点。 */
function readDeclaredAnchor(tmp, rel) {
  const src = fs.readFileSync(path.join(tmp, gateRel), "utf8");
  const block = src.match(/independentVersionLines\s*=\s*new Map\(\[([\s\S]*?)\]\)/);
  if (!block) return null;
  for (const m of block[1].matchAll(/\[\s*"([^"]+)"\s*,\s*"([^"]+)"\s*\]/g)) {
    if (m[1] === rel) return m[2];
  }
  return null;
}

/** 改写副本里门禁源码（仅副本，真实文件不动）。 */
function patchGateSource(tmp, mutator) {
  const p = path.join(tmp, gateRel);
  const raw = fs.readFileSync(p, "utf8");
  const next = mutator(raw);
  if (next === raw) throw new Error("spec: 门禁副本改写未命中任何内容");
  fs.writeFileSync(p, next, "utf8");
}

// ---------------------------------------------------------------- P1 正样本
// 门禁契约已演进为「登记 + 显式独立版本线」：pony-test-support 的硬锚点是 0.1.0，
// 不参与 core 比对。因此真实仓库本身就是干净放行状态，P1 无需任何预处理。
// P1 只负责证明「干净状态不无脑红」；异常必红由 N1/N2/N3/N4/N5/C2 覆盖。
withSandbox((tmp) => {
  const { exit } = runGate(tmp);
  record("P1", "未改动副本，干净状态下门禁放行", "exit 0", exit, exit === 0);
});

// ------------------------------------------------- N1 清单内 core crate 改歪
withSandbox((tmp) => {
  const rel = "crates/pony-agent-core/Cargo.toml";
  const before = fs.readFileSync(path.join(tmp, rel), "utf8");
  const cur = before.match(/^version\s*=\s*"(\d+\.\d+\.\d+)"/m)[1];
  skewCargoVersion(tmp, rel, "9.9.9");
  const { exit } = runGate(tmp);
  record("N1", `${rel} 版本改歪（原 ${cur} → 9.9.9）`, "exit 非 0", exit, exit !== 0);
});

// --------------------------- N2 独立版本线锚点（本次任务核心断言）
// pony-test-support 走独立版本线，硬锚点由门禁的 independentVersionLines 声明。
// 判据分两段，恢复鉴别力：
//   N2a 副本里它 == 声明锚点 → 门禁放行（证明锚点比对真的在跑，不是漏报空转）
//   N2b 改歪到 9.9.9          → 门禁报错
// 若门禁清单根本没覆盖该 crate，N2b 会漏报 exit 0 → 红。
withSandbox((tmp) => {
  const rel = "crates/pony-test-support/Cargo.toml";
  const declared = readDeclaredAnchor(tmp, rel);
  if (declared === null) {
    record(
      "N2a",
      "门禁源码中读不到 independentVersionLines 声明锚点，无法构造样本",
      "exit 0",
      "N/A",
      false,
    );
    record("N2b", "同上，样本无法构造", "exit 非 0", "N/A", false);
    return;
  }

  // N2a：显式对齐到声明锚点，门禁应放行
  skewCargoVersion(tmp, rel, declared);
  const a = runGate(tmp);
  record(
    "N2a",
    `${rel} 等于声明锚点 ${declared} 时门禁放行（证明锚点比对真实生效）`,
    "exit 0",
    a.exit,
    a.exit === 0,
  );

  // N2b：在锚点基础上改歪，门禁必须报错
  skewCargoVersion(tmp, rel, "9.9.9");
  const b = runGate(tmp);
  record(
    "N2b",
    `${rel} 从锚点 ${declared} 改歪为 9.9.9，门禁清单未覆盖该 crate 时会漏报`,
    "exit 非 0",
    b.exit,
    b.exit !== 0,
  );
});

// ------------------------------------------------- N3 tauri 四处之一改歪
const tauriCases = [
  {
    id: "N3a",
    rel: "package.json",
    desc: "package.json version 改歪",
    mutate: (tmp) => skewJsonVersion(tmp, "package.json", "9.9.9"),
  },
  {
    id: "N3b",
    rel: "src-tauri/Cargo.toml",
    desc: "src-tauri/Cargo.toml version 改歪",
    mutate: (tmp) => skewCargoVersion(tmp, "src-tauri/Cargo.toml", "9.9.9"),
  },
  {
    id: "N3c",
    rel: "src-tauri/tauri.conf.json",
    desc: "src-tauri/tauri.conf.json version 改歪",
    mutate: (tmp) => skewJsonVersion(tmp, "src-tauri/tauri.conf.json", "9.9.9"),
  },
  {
    id: "N3d",
    rel: ".version.json",
    desc: ".version.json tauri 三元组改歪",
    mutate: (tmp) => {
      const p = path.join(tmp, ".version.json");
      const obj = JSON.parse(fs.readFileSync(p, "utf8"));
      obj.tauri = { major: 9, minor: 9, patch: 9 };
      fs.writeFileSync(p, `${JSON.stringify(obj, null, 2)}\n`, "utf8");
    },
  },
];
for (const c of tauriCases) {
  withSandbox((tmp) => {
    c.mutate(tmp);
    const { exit } = runGate(tmp);
    record(c.id, c.desc, "exit 非 0", exit, exit !== 0);
  });
}

// ------------------------------------------------- C1 core crate 覆盖率断言
{
  const gateSrc = fs.readFileSync(path.join(repoRoot, gateRel), "utf8");
  const listMatch = gateSrc.match(/coreCargoFiles\s*=\s*\[([\s\S]*?)\]/);
  const listed = listMatch
    ? [...listMatch[1].matchAll(/"([^"]+)"/g)].map((m) => m[1])
    : [];
  const actual = fs
    .readdirSync(path.join(repoRoot, "crates"), { withFileTypes: true })
    .filter((d) => d.isDirectory() && fs.existsSync(path.join(repoRoot, "crates", d.name, "Cargo.toml")))
    .map((d) => `crates/${d.name}/Cargo.toml`)
    .sort();
  const missing = actual.filter((p) => !listed.includes(p));
  const extra = listed.filter((p) => !actual.includes(p));
  const ok = missing.length === 0 && extra.length === 0 && listed.length === actual.length;
  record(
    "C1",
    `core crate 覆盖率：crates/ 实际 ${actual.length} 个，门禁清单 ${listed.length} 个；缺失=[${missing.join(", ")}] 多余=[${extra.join(", ")}]`,
    "清单完整覆盖实际 crate",
    ok ? 0 : 1,
    ok,
  );
}

// ------------------------------------------- C2 清单脱管防护（新建未登记 crate）
// 关键：样本的 version 必须**等于 core 当前版本**（版本完全合规），
// 使其唯一缺陷是「未登记」。这样：
//   - 门禁正确时：只能靠脱管检测（unregistered）报错 → exit 非 0 → PASS
//   - 脱管检测失效时：版本比对会放行它 → exit 0 → FAIL（真正抓住）
// 若样本 version 写成 9.9.9，就会被「版本不一致」兜住，判据退化成测版本比对，
// 名不副实。
// core 版本从副本的 .version.json 动态读取，避免硬编码随发版漂移而失真。
withSandbox((tmp) => {
  const rel = "crates/pony-brand-new/Cargo.toml";
  const state = JSON.parse(fs.readFileSync(path.join(tmp, ".version.json"), "utf8"));
  const coreVer = `${state.core.major}.${state.core.minor}.${state.core.patch}`;
  const p = path.join(tmp, rel);
  fs.mkdirSync(path.dirname(p), { recursive: true });
  fs.writeFileSync(
    p,
    ['[package]', 'name = "pony-brand-new"', `version = "${coreVer}"`, 'edition = "2021"', ''].join("\n"),
    "utf8",
  );
  const { exit } = runGate(tmp);
  record(
    "C2",
    `副本新增未登记 crate ${rel}，版本合规（= core ${coreVer}）、唯一缺陷是未登记；门禁必须仅靠脱管检测报错`,
    "exit 非 0",
    exit,
    exit !== 0,
  );
});

// ------------------------------- N4 清单登记但磁盘不存在（运行时断言，禁未捕获崩溃）
withSandbox((tmp) => {
  const gateSrc = fs.readFileSync(path.join(tmp, gateRel), "utf8");
  const listMatch = gateSrc.match(/coreCargoFiles\s*=\s*\[([\s\S]*?)\]/);
  const listed = listMatch
    ? [...listMatch[1].matchAll(/"([^"]+)"/g)].map((m) => m[1])
    : [];
  const victim = listed.filter((rel) => fs.existsSync(path.join(tmp, rel))).pop();
  if (!victim) {
    record("N4", "门禁清单为空或清单内 crate 在副本中均不存在，无法构造样本", "exit 1 且有可读错误", "N/A", false);
  } else {
    fs.rmSync(path.join(tmp, victim), { recursive: true, force: true });
    const { exit, out } = runGate(tmp);
    const crashed = /^\s+at\s/m.test(out) || /\bUncaught\b/.test(out);
    const mentions = out.includes(path.basename(path.dirname(victim)));
    const ok = exit === 1 && !crashed && mentions;
    record(
      "N4",
      `从副本删除清单内 crate ${victim}；期望 exit 1、有可读错误信息且无未捕获异常栈（crashed=${crashed}，提到该 crate=${mentions}）`,
      "exit 1 且可读报错",
      exit,
      ok,
    );
  }
});

// ------------------- N5 独立版本线登记表自身的脱管防护（病根回归防护）
// N5a：登记表项未在 coreCargoFiles 登记 → 门禁必须报错
withSandbox((tmp) => {
  const ghost = "crates/pony-ghost/Cargo.toml";
  try {
    patchGateSource(tmp, (src) =>
      src.replace(
        /independentVersionLines\s*=\s*new Map\(\[([\s\S]*?)\]\)/,
        (whole, body) => `independentVersionLines = new Map([${body}\n  ["${ghost}", "0.1.0"],\n])`,
      ),
    );
  } catch (err) {
    record(
      "N5a",
      `门禁缺少 independentVersionLines 声明，无法验证登记表脱管防护（改写副本未命中：${err.message}）`,
      "exit 非 0 且点名该条目",
      "N/A",
      false,
    );
    return;
  }
  const { exit, out } = runGate(tmp);
  const mentions = out.includes(ghost);
  record(
    "N5a",
    `副本里给 independentVersionLines 加未登记条目 ${ghost}（仅改副本门禁源码，真实文件不动）；门禁必须报错并点名该条目（提到=${mentions}）`,
    "exit 非 0 且点名该条目",
    exit,
    exit !== 0 && mentions,
  );
});

// N5b：锚点漂移 —— 声明值从真实锚点改成 9.9.9，门禁必须报错
withSandbox((tmp) => {
  const rel = "crates/pony-test-support/Cargo.toml";
  const declared = readDeclaredAnchor(tmp, rel);
  if (declared === null) {
    record(
      "N5b",
      "门禁缺少 independentVersionLines 声明（读不到声明锚点），无法验证锚点漂移防护",
      "exit 非 0",
      "N/A",
      false,
    );
    return;
  }
  try {
    patchGateSource(tmp, (src) =>
      src.replace(
        new RegExp(`(\\["${rel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}"\\s*,\\s*)"${declared.replace(/\./g, "\\.")}"`),
        '$1"9.9.9"',
      ),
    );
  } catch (err) {
    record(
      "N5b",
      `门禁缺少 independentVersionLines 声明，无法验证锚点漂移防护（改写副本未命中：${err.message}）`,
      "exit 非 0",
      "N/A",
      false,
    );
    return;
  }
  const { exit } = runGate(tmp);
  record(
    "N5b",
    `副本里把 ${rel} 的声明锚点从 ${declared} 漂移到 9.9.9（仅改副本门禁源码，真实文件不动）`,
    "exit 非 0",
    exit,
    exit !== 0,
  );
});

printSummaryAndExit();

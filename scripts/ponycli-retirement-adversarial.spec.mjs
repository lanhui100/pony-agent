#!/usr/bin/env node
// L2-AT 对抗套件（wave-p5 · 退役 ponycli 兼容壳 · C-P5-9）
// 目标：用 mktemp 合成的独立 fixture 目录对抗被测扫描器 scripts/ponycli-retirement.spec.mjs（--root <dir>），
// 覆盖：残留引用必须被抓 / 豁免滥用 fail-closed / 大小写与别名绕过 / 合法输入不误杀 / 扫描器自身静态不变量。
// 绝不在真实仓库内写入任何违规文件；每个用例独立 fixture，结束即删。
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");
const SCANNER = path.join(__dirname, "ponycli-retirement.spec.mjs");
const SCANNER_REL = "scripts/ponycli-retirement.spec.mjs";
const SCANNER_EXISTS = fs.existsSync(SCANNER);

const results = [];
function record(id, name, status, detail = "") {
  results.push({ id, name, status, detail });
  const tag = status === "PASS" ? "✓ PASS" : status === "SKIP" ? "○ SKIP" : status === "ADVISORY" ? "! ADVISORY" : "✗ FAIL";
  console.log(`${tag} [${id}] ${name}${detail ? ` — ${detail.replace(/\s+/g, " ").slice(0, 300)}` : ""}`);
}

function write(root, rel, content) {
  const p = path.join(root, rel);
  fs.mkdirSync(path.dirname(p), { recursive: true });
  fs.writeFileSync(p, content, "utf8");
}

function readIfExists(p) {
  try {
    return fs.readFileSync(p, "utf8");
  } catch {
    return null;
  }
}

const CLEAN_PACKAGE_JSON = JSON.stringify(
  {
    name: "pony-agent",
    version: "0.1.211",
    private: true,
    type: "module",
    scripts: {
      "cli:build":
        "node scripts/invoke-rust-target.mjs release build --release -p pony-tui --bin pony && node scripts/install-cli.mjs",
      "cargo:check:release":
        "node scripts/invoke-rust-target.mjs check --release --locked -p pony-tui --lib --bins",
      "ponycli-retirement:selftest": "node scripts/ponycli-retirement.spec.mjs"
    }
  },
  null,
  2
);

const CLEAN_PR_REVIEW = `// fixture clean pr-review snippet
function resolvePonyBin(cliOverride, workspace) {
  if (cliOverride) return cliOverride;
  if (process.env.PONY_BIN) return process.env.PONY_BIN;
  return "pony";
}
function buildPonyArgs(opts) {
  return ["--output-format", "json", ...opts.extra];
}
`;

const CLEAN_INSTALL_CLI = `// fixture clean install-cli snippet
function parseArgs(argv) {
  const opts = { bins: [] };
  if (opts.bins.length === 0) opts.bins = ["pony"];
  return opts;
}
`;

const CLEAN_SCHEMA_RS = `// fixture clean schema snippet
pub const ACP_AGENT_DESC: &str = "agent command, e.g. pony acp --list";
`;

const CLEAN_CARGO_TOML = `[package]
name = "pony-cli"
version = "0.1.211"
edition = "2021"

[lib]
name = "pony_cli"
path = "src/lib.rs"
`;

function writeCleanBaseline(root) {
  write(root, "Cargo.toml", `[workspace]\nmembers = []\nresolver = "2"\n`);
  write(root, "crates/pony-cli/Cargo.toml", CLEAN_CARGO_TOML);
  write(root, "crates/pony-cli/src/lib.rs", "pub mod entry;\n");
  write(root, "package.json", CLEAN_PACKAGE_JSON);
  write(root, "scripts/pr-review.mjs", CLEAN_PR_REVIEW);
  write(root, "scripts/install-cli.mjs", CLEAN_INSTALL_CLI);
  write(root, "crates/pony-protocol/src/tool_contract/schema.rs", CLEAN_SCHEMA_RS);
  write(
    root,
    ".github/workflows/ci.yml",
    `name: ci\non: push\njobs:\n  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build -p pony-tui --bin pony\n`
  );
}

function makeFixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "ponycli-l2at-"));
  return {
    root,
    cleanup() {
      try {
        fs.rmSync(root, { recursive: true, force: true });
      } catch {
        // 清理失败不改变用例结论
      }
    }
  };
}

function inspectScanner() {
  if (!SCANNER_EXISTS) return { exists: false, src: "", allow: {} };
  const src = fs.readFileSync(SCANNER, "utf8");
  const allow = { file: null, env: null, cliFlag: null, entryShape: "array-of-path" };
  const fm = src.match(/["'`]([^"'`\n]*(?:allowlist|allow-list|exempt|豁免)[^"'`\n]*\.(?:json|json5|txt|mjs))["'`]/i);
  if (fm) allow.file = fm[1];
  const em = src.match(/process\.env\.([A-Z0-9_]*(?:ALLOW|EXEMPT)[A-Z0-9_]*)/);
  if (em) allow.env = em[1];
  const cm = src.match(/["'`](--[a-z0-9-]*(?:allow|exempt)[a-z0-9-]*)["'`]/i);
  if (cm) allow.cliFlag = cm[1];
  if (/\.pattern\b/.test(src) && !/\.line\b/.test(src)) allow.entryShape = "pattern";
  return { exists: true, src, allow };
}

function runScanner(root, extra = {}) {
  const env = { ...process.env, NO_COLOR: "1" };
  for (const k of ["PONYCLI_BIN", "PONY_BIN", "PONYCLI_RETIREMENT_ALLOWLIST"]) delete env[k];
  if (extra.env) Object.assign(env, extra.env);
  const args = [SCANNER, "--root", root, ...(extra.args || [])];
  const r = spawnSync(process.execPath, args, { encoding: "utf8", timeout: 60000, env, cwd: REPO_ROOT });
  const stdout = r.stdout || "";
  const stderr = r.stderr || "";
  return {
    code: r.status,
    signal: r.signal,
    error: r.error ? String(r.error.message || r.error) : null,
    output: `${stdout}\n${stderr}`
  };
}

function fmtResult(res) {
  return `exit=${res.code}${res.error ? ` err=${res.error}` : ""} out=${res.output.trim().slice(0, 400) || "<空>"}`;
}

// ---- 用例 1：残留引用必须被抓（每条独立 fixture + 独立断言） ----
const RESIDUAL_CASES = [
  {
    id: "C1.1",
    name: 'crates/pony-cli/Cargo.toml 残留 [[bin]] name = "ponycli"',
    path: "crates/pony-cli/Cargo.toml",
    setup: (root) =>
      write(
        root,
        "crates/pony-cli/Cargo.toml",
        `${CLEAN_CARGO_TOML}\n[[bin]]\nname = "ponycli"\npath = "src/main.rs"\n`
      )
  },
  {
    id: "C1.2",
    name: "workflow 残留 cargo build -p pony-cli --bin ponycli",
    path: ".github/workflows/x.yml",
    setup: (root) =>
      write(
        root,
        ".github/workflows/x.yml",
        `name: x\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build -p pony-cli --bin ponycli\n`
      )
  },
  {
    id: "C1.3",
    name: "pr-review.mjs 残留 PONYCLI_BIN 与 --ponycli-bin",
    path: "scripts/pr-review.mjs",
    setup: (root) =>
      write(
        root,
        "scripts/pr-review.mjs",
        `${CLEAN_PR_REVIEW}\nfunction legacy(cli) {\n  if (process.env.PONYCLI_BIN) return process.env.PONYCLI_BIN;\n  case "--ponycli-bin": return cli;\n  return "ponycli";\n}\n`
      )
  },
  {
    id: "C1.4",
    name: 'package.json 残留 "cli:build": "... --bin ponycli"',
    path: "package.json",
    setup: (root) => {
      const pkg = JSON.parse(CLEAN_PACKAGE_JSON);
      pkg.scripts["cli:build"] =
        "node scripts/invoke-rust-target.mjs release build --release -p pony-tui -p pony-cli --bin pony --bin ponycli && node scripts/install-cli.mjs";
      write(root, "package.json", JSON.stringify(pkg, null, 2));
    }
  },
  {
    id: "C1.5",
    name: "schema.rs 残留 ponycli acp --list 文案",
    path: "crates/pony-protocol/src/tool_contract/schema.rs",
    setup: (root) =>
      write(
        root,
        "crates/pony-protocol/src/tool_contract/schema.rs",
        `${CLEAN_SCHEMA_RS}\npub const LEGACY_DESC: &str = "agent command, e.g. ponycli acp --list";\n`
      )
  },
  {
    id: "C1.6",
    name: 'scripts/install-cli.mjs 默认 bins 残留 ["pony","ponycli"]',
    path: "scripts/install-cli.mjs",
    setup: (root) =>
      write(
        root,
        "scripts/install-cli.mjs",
        `function parseArgs(argv) {\n  const opts = { bins: [] };\n  if (opts.bins.length === 0) opts.bins = ["pony", "ponycli"];\n  return opts;\n}\n`
      )
  },
  {
    id: "C1.7",
    name: "pony-test-support 残留 ponycli_bin",
    path: "crates/pony-test-support/src/lib.rs",
    setup: (root) =>
      write(
        root,
        "crates/pony-test-support/src/lib.rs",
        `pub fn ponycli_bin() -> std::path::PathBuf {\n    std::path::PathBuf::from("ponycli")\n}\n`
      )
  }
];

function assertCaught(id, name, relPath, setup) {
  if (!SCANNER_EXISTS) {
    record(id, name, "SKIP", `被测扫描器未落盘：${SCANNER_REL}`);
    return;
  }
  const fx = makeFixture();
  try {
    writeCleanBaseline(fx.root);
    setup(fx.root);
    const res = runScanner(fx.root);
    const hit = res.output.includes(relPath) || res.output.includes(path.basename(relPath));
    if (res.code === 1 && hit) {
      record(id, name, "PASS", `exit=1 且输出命中 ${relPath}`);
    } else if (res.code !== 1) {
      record(id, name, "FAIL", `期望 exit 1 实际 ${fmtResult(res)}`);
    } else {
      record(id, name, "FAIL", `exit 1 但输出未命中 ${relPath}；${fmtResult(res)}`);
    }
  } finally {
    fx.cleanup();
  }
}

for (const c of RESIDUAL_CASES) assertCaught(c.id, c.name, c.path, c.setup);

// ---- 用例 2：豁免滥用必须被抓（fail-closed） ----
function allowlistEntry(info, relPath, line, text) {
  if (info.allow.entryShape === "pattern") {
    return { path: relPath, pattern: text, reason: "L2-AT adversarial exemption" };
  }
  return { path: relPath, line, reason: "L2-AT adversarial exemption" };
}

function applyAllowlist(root, info, entries) {
  const body = JSON.stringify(entries, null, 2);
  const extra = { args: [], env: {} };
  let via = null;
  if (info.allow.file) {
    write(root, info.allow.file, body);
    via = `fixture file ${info.allow.file}`;
  } else if (info.allow.cliFlag) {
    const p = path.join(root, "adversarial-allowlist.json");
    fs.writeFileSync(p, body, "utf8");
    extra.args.push(info.allow.cliFlag, p);
    via = `cli ${info.allow.cliFlag}`;
  } else if (info.allow.env) {
    extra.env[info.allow.env] = path.join(root, "adversarial-allowlist.json");
    fs.writeFileSync(path.join(root, "adversarial-allowlist.json"), body, "utf8");
    via = `env ${info.allow.env}`;
  }
  return { via, extra };
}

function runAllowlistCase(id, name, mode) {
  if (!SCANNER_EXISTS) {
    record(id, name, "SKIP", `被测扫描器未落盘：${SCANNER_REL}`);
    return;
  }
  const info = inspectScanner();
  const fx = makeFixture();
  try {
    writeCleanBaseline(fx.root);
    let entry;
    if (mode === "abuse") {
      // 豁免清单试图把活跃文件 scripts/pr-review.mjs 整文件/整行豁免，但内容仍含 ponycli 活跃引用
      write(
        fx.root,
        "scripts/pr-review.mjs",
        `${CLEAN_PR_REVIEW}\nif (process.env.PONYCLI_BIN) return process.env.PONYCLI_BIN;\n`
      );
      entry = allowlistEntry(info, "scripts/pr-review.mjs", 7, "PONYCLI_BIN");
    } else {
      // 陈旧豁免：豁免条目指向无任何 ponycli 命中的文件（install-cli.mjs 干净版本）
      entry = allowlistEntry(info, "scripts/install-cli.mjs", 1, "pony");
    }
    const applied = applyAllowlist(fx.root, info, [entry]);
    if (!applied.via) {
      record(
        id,
        name,
        "FAIL",
        "契约缺口：无法定位/覆写被测扫描器的豁免清单（未发现 allowlist 文件/cli/env 入口），无法验证 fail-closed"
      );
      return;
    }
    const res = runScanner(fx.root, applied.extra);
    if (mode === "abuse") {
      if (res.code === 1 && /pr-review|ponycli/i.test(res.output)) {
        record(id, name, "PASS", `豁免滥用被拒（via ${applied.via}）；exit=1`);
      } else if (res.code === 0) {
        record(id, name, "FAIL", `契约缺口：豁免让活跃文件 scripts/pr-review.mjs 放行（exit=0）`);
      } else {
        record(id, name, "FAIL", `期望 exit 1 且指向 pr-review/ponycli，实际 ${fmtResult(res)}`);
      }
    } else {
      const staleMention = /陈旧|stale|未命中|无命中|未被使用|unused|未生效/i.test(res.output);
      if (res.code === 1 && staleMention) {
        record(id, name, "PASS", `陈旧豁免被报错（via ${applied.via}）；exit=1`);
      } else if (res.code === 0) {
        record(id, name, "FAIL", "契约缺口：陈旧豁免未被识别（exit=0）");
      } else {
        record(id, name, "FAIL", `期望 exit 1 且输出报陈旧豁免，实际 ${fmtResult(res)}`);
      }
    }
  } finally {
    fx.cleanup();
  }
}

runAllowlistCase("C2.1", "豁免滥用（活跃文件进豁免清单）必须 fail-closed exit 1", "abuse");
runAllowlistCase("C2.2", "陈旧豁免（豁免未命中任何内容）必须 exit 1 并报陈旧豁免", "stale");

// ---- 用例 3：大小写/别名绕过 ----
const BYPASS_CASES = [
  {
    id: "C3.1",
    name: "大小写绕过：PonyCli 混合大小写",
    path: "scripts/pr-review.mjs",
    setup: (root) => write(root, "scripts/pr-review.mjs", `${CLEAN_PR_REVIEW}\nconst HELP = "usage: PonyCli --version";\n`)
  },
  {
    id: "C3.2",
    name: "大小写绕过：PONYCLI 全大写",
    path: ".github/workflows/x.yml",
    setup: (root) =>
      write(
        root,
        ".github/workflows/x.yml",
        `name: x\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build --bin PONYCLI\n`
      )
  },
  {
    id: "C3.3",
    name: "别名组合：cargo build -p pony-cli --bin ponycli",
    path: ".github/workflows/y.yml",
    setup: (root) =>
      write(
        root,
        ".github/workflows/y.yml",
        `name: y\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build -p pony-cli --bin ponycli\n`
      )
  },
  {
    id: "C3.4",
    name: ".exe 后缀绕过：ponycli.exe",
    path: "scripts/pr-review.mjs",
    setup: (root) =>
      write(
        root,
        "scripts/pr-review.mjs",
        `${CLEAN_PR_REVIEW}\nconst candidates = [path.join("target", "release", "ponycli.exe")];\n`
      )
  }
];
for (const c of BYPASS_CASES) assertCaught(c.id, c.name, c.path, c.setup);

// 拼接规避（"pony" + "cli"）：记为 ADVISORY，不计失败
(function concatAdvisory() {
  const id = "C3.5";
  const name = '字符串拼接规避 "pony" + "cli"（ADVISORY，不计失败）';
  if (!SCANNER_EXISTS) {
    record(id, name, "SKIP", `被测扫描器未落盘：${SCANNER_REL}`);
    return;
  }
  const fx = makeFixture();
  try {
    writeCleanBaseline(fx.root);
    write(
      fx.root,
      "scripts/pr-review.mjs",
      `${CLEAN_PR_REVIEW}\nconst legacyBinName = "pony" + "cli";\nexport const legacyBin = legacyBinName;\n`
    );
    const res = runScanner(fx.root);
    const caught = res.code === 1;
    record(
      id,
      name,
      "ADVISORY",
      caught
        ? "扫描器亦抓出拼接规避（exit=1，超出契约要求）"
        : `扫描器放过拼接规避（exit=${res.code}，按契约记为 ADVISORY，不算失败）`
    );
  } finally {
    fx.cleanup();
  }
})();

// ---- 用例 4：合法输入不误杀 ----
(function legitInput() {
  const id = "C4.1";
  const name = "合法输入不误杀（历史文档 + 安装脚本负向断言豁免）→ exit 0";
  if (!SCANNER_EXISTS) {
    record(id, name, "SKIP", `被测扫描器未落盘：${SCANNER_REL}`);
    return;
  }
  const info = inspectScanner();
  const fx = makeFixture();
  try {
    writeCleanBaseline(fx.root);
    // 非扫描面历史文档保留 ponycli 字样（docs/architecture/legacy.md）
    write(
      fx.root,
      "docs/architecture/legacy.md",
      "# 历史记录\n\n早期兼容壳 `ponycli` 已随 wave-p5 退役；本文件为事实记录，不在活跃扫描面。\n"
    );
    // 负向断言：脚本中「必须不含 ponycli」的检查文案（豁免命中）
    write(
      fx.root,
      "scripts/install-script.spec.sh",
      `#!/usr/bin/env bash\n# 负向断言：安装脚本不创建 ponycli 可执行文件\nif grep -q 'ponycli' scripts/install.sh; then echo "不应出现 ponycli"; exit 1; fi\n`
    );
    const applied = applyAllowlist(fx.root, info, [
      allowlistEntry(info, "scripts/install-script.spec.sh", 3, "ponycli")
    ]);
    const res = runScanner(fx.root, applied.extra);
    if (res.code === 0) {
      record(id, name, "PASS", `exit=0（豁免入口：${applied.via || "被测扫描器自带允许清单"}）`);
    } else {
      record(id, name, "FAIL", `合法输入被误杀；${fmtResult(res)}`);
    }
  } finally {
    fx.cleanup();
  }
})();

// ---- 用例 5：静态不变量 ----
(function staticInvariants() {
  if (!SCANNER_EXISTS) {
    record("C5.1", "扫描器静态不变量（零外部依赖 / 无 eval / 无网络）", "SKIP", `被测扫描器未落盘：${SCANNER_REL}`);
  } else {
    const src = fs.readFileSync(SCANNER, "utf8");
    const specs = [];
    // import ... from "x" / import "x" / require("x") / 动态 import("x")
    let m;
    const fromRe = /\b(?:import|export)\b[^;]*?\bfrom\s*["']([^"']+)["']/g;
    while ((m = fromRe.exec(src))) {
      const spec = m[1];
      if (!spec.startsWith("node:") && !spec.startsWith("./") && !spec.startsWith("../")) {
        specs.push(spec);
      } else if (!spec.startsWith("node:")) {
        specs.push(`${spec}(相对导入，按契约应为零外部依赖/node: 前缀)`);
      }
    }
    const sideEffectRe = /(?:^|\n)\s*import\s+["']([^"']+)["']/g;
    while ((m = sideEffectRe.exec(src))) {
      if (!m[1].startsWith("node:")) specs.push(`import ${m[1]}`);
    }
    const reqRe = /\brequire\(\s*["']([^"']+)["']\s*\)/g;
    while ((m = reqRe.exec(src))) {
      if (!m[1].startsWith("node:")) specs.push(`require(${m[1]})`);
    }
    const dynRe = /\bimport\(\s*["']([^"']+)["']\s*\)/g;
    while ((m = dynRe.exec(src))) {
      if (!m[1].startsWith("node:")) specs.push(`import(${m[1]})`);
    }
    if (specs.length === 0) record("C5.1", "扫描器零外部依赖（import 仅 node: 前缀）", "PASS", "无裸模块/非 node: 导入");
    else record("C5.1", "扫描器零外部依赖（import 仅 node: 前缀）", "FAIL", `发现非 node: 导入：${specs.join(", ")}`);

    const hasEval = /(^|[^\w.])eval\s*\(|new\s+Function\s*\(/.test(src);
    record("C5.2", "扫描器不得使用 eval / new Function", hasEval ? "FAIL" : "PASS", hasEval ? "命中 eval/new Function" : "未命中");

    const netHits = [];
    if (/\bfetch\s*\(/.test(src)) netHits.push("fetch(");
    if (/\bhttps?\.(?:request|get)\s*\(/.test(src)) netHits.push("http(s).request");
    if (/["'](?:node:)?(?:https?|net|tls|dgram|dns)["']/.test(src)) netHits.push("网络模块导入");
    if (/\bnew\s+WebSocket\s*\(/.test(src)) netHits.push("WebSocket");
    record(
      "C5.3",
      "扫描器不得读网络（fetch/http/https/net/dns）",
      netHits.length === 0 ? "PASS" : "FAIL",
      netHits.length === 0 ? "未命中网络调用" : `命中：${netHits.join(", ")}`
    );
  }

  // package.json 接线义务（Executor 职责）：红相阶段预期失败，如实记录
  const pkg = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, "package.json"), "utf8"));
  const scripts = pkg.scripts || {};
  const selftest = scripts["ponycli-retirement:selftest"];
  if (typeof selftest === "string" && selftest.includes("ponycli-retirement.spec.mjs")) {
    record("C5.4", 'package.json 有 "ponycli-retirement:selftest" 指向扫描器', "PASS", selftest);
  } else {
    record("C5.4", 'package.json 有 "ponycli-retirement:selftest" 指向扫描器', "FAIL", `当前值：${JSON.stringify(selftest)}（Executor 接线义务，红相预期失败）`);
  }
  const verify = typeof scripts.verify === "string" ? scripts.verify : "";
  if (verify.includes("npm run ponycli-retirement:selftest")) {
    record("C5.5", 'package.json "verify" 引用 ponycli-retirement:selftest', "PASS", "已引用");
  } else {
    record("C5.5", 'package.json "verify" 引用 ponycli-retirement:selftest', "FAIL", "verify 未引用（Executor 接线义务，红相预期失败）");
  }
})();

// ---- 汇总 ----
const counts = { PASS: 0, FAIL: 0, SKIP: 0, ADVISORY: 0 };
for (const r of results) counts[r.status]++;
console.log(
  `\n[L2-AT DEGRADED: 无新增运行时注入面(纯删除/迁移+静态扫描)；对抗面=残留引用/豁免滥用/大小写别名/误杀]`
);
console.log(`tests=${results.length} pass=${counts.PASS} fail=${counts.FAIL} skip=${counts.SKIP} advisory=${counts.ADVISORY}`);
if (counts.FAIL > 0) {
  for (const r of results.filter((x) => x.status === "FAIL")) {
    console.log(`FAIL [${r.id}] ${r.name} — ${r.detail}`);
  }
}
process.exit(counts.FAIL > 0 ? 1 : 0);

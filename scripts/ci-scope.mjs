#!/usr/bin/env node
// CI 变更面判定：决定本次改动是否需要 Rust 全量检查（cargo check / clippy / cargo test）。
//
// 契约（两条，改动前先读）：
//   1. **fail-safe 方向是「跑全量」**：任何拿不准的路径、解析不了 base、git 命令失败，
//      一律判 needs_rust=true。判错方向的代价不对称——多跑一次是几分钟机器时间，
//      少跑一次是「门禁静默消失」。
//   2. **本脚本永远 exit 0**：它的输出是下游 job 的 if 输入。脚本非零退出会让
//      changes job 失败、Rust job 被 skip，required check `verify` 随之消失，PR 直接卡死；
//      这比「多跑一次」严重得多。所以异常只降级为 true，不向上抛。
//
// 用法：
//   node scripts/ci-scope.mjs --base <sha> [--head HEAD] [--json]
// 输出（stdout，可直接 >> $GITHUB_OUTPUT）：
//   needs_rust=true|false
//   needs_frontend=true|false
//   needs_core=true|false
//   needs_tui=true|false
//   needs_cli=true|false
//   needs_tauri=true|false
//   needs_review=true|false
//   scope_reason=code|docs-only|frontend-only|empty-diff|no-base|error
//
// needs_review：本次改动是否需要 **LLM 代码审查**（`pony Headless Review`）。
//   口径 = `isReviewSkippableFile` 对**全部**变更路径都返回 true 时才是 false，否则 true。
//   **不是** `needs_rust || needs_frontend`：`.agents/skills/*.md` 两者皆 false（对 Rust 是文档面），
//   却必须审查（它是 agent 的可执行契约）。同理根 `AGENTS.md`、`docs/AGENTS.md`、`docs/standards/`
//   都是 agent 自动加载的治理契约，改它们等于改 agent 行为，一并排除在跳过面外。
//   为什么复用本脚本而不是在 workflow 里另写白名单：文档面判定只能有一份真值，
//   两处各写一遍必然漂移（改了一处忘另一处 = 门禁静默失效）。
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";

// 即使文件以 .md 结尾也要跑全量的树：.meta 的 lint 表是真值源、.github 里是 CI 自身、
// scripts/Cargo 根定义影响全工作区。路径一旦落在这里，全量判定短路为 true。
const GLOBAL_UNSAFE_PREFIXES = [
  ".github/",
  ".meta/",
  ".githooks/",
  "scripts/",
  "Cargo.toml",
  "Cargo.lock",
  "rust-toolchain.toml",
];

// 纯前端面：只影响 Vite/TS 构建与 vitest，**不进入任何 Rust 编译单元**，
// 故不需要 Rust 全量门（省下 Windows 近 30min + 三平台矩阵）。
// 例外口径（必须仍判 needs_rust=true）：
//   - `src/types/`：Rust serde 线缆键的 TS 镜像，由 `docs/contracts/ts-contract.snapshot.json`
//     与 `npm run contract:check` 双向核对；
//   - `docs/contracts/`：Rust conformance / ts_contract_snapshot 测试的事实源（见下方分支）。
// 新增 src 子目录默认落在这里（fail-open 到「前端面」）——前端树里出现 Rust 依赖前的
// 结构性前提是「它得先被 Rust 编译单元引用」，那种改动必然同时落在 crates/ 或 src-tauri/。
const FRONTEND_ONLY_PREFIX = "src/";
const FRONTEND_ONLY_EXCLUDE_PREFIXES = ["src/types/"];

// 与 Rust 侧核心编译面（含其传递下游）对齐；用于保证旧契约 needs_rust 的保守边界。
const FRONTEND_CODE_PREFIXES = [
  "src/",
  "tests/",
  "public/",
  "index.html",
  "package.json",
  "package-lock.json",
  "vite.config",
  "tsconfig",
  "vitest.config",
];

const CORE_CRATE_PREFIXES = [
  "crates/pony-protocol/",
  "crates/pony-observability/",
  "crates/pony-storage/",
  "crates/pony-provider/",
  "crates/pony-tools/",
  "crates/pony-acp/",
  "crates/pony-agent-core/",
  "crates/pony-workflow/",
  "crates/pony-http/",
];

const TUI_PREFIXES = ["crates/pony-tui/", "tools/tui-audit/"];
const CLI_PREFIXES = ["crates/pony-cli/"];
const TAURI_PREFIXES = ["src-tauri/"];
const TEST_SUPPORT_PREFIXES = ["crates/pony-test-support/"];

const UNSAFE_PREFIXES = [
  ...GLOBAL_UNSAFE_PREFIXES,
  ...FRONTEND_CODE_PREFIXES,
  "crates/",
  "src-tauri/",
  "tools/",
];

// 纯文档/账本树：只改这里不影响 Rust 编译与前端测试面。
const SAFE_PREFIXES = ["docs/", "backlog/", "openspec/", ".agents/notes/", ".agents/skills/"];

function isDocsOnlyFile(file) {
  if (UNSAFE_PREFIXES.some((p) => file.startsWith(p))) return false;
  // docs/contracts 虽在 docs/ 下，却是 Rust 侧 conformance / ts_contract_snapshot 测试的
  // 事实源（schema 与 ts-contract.snapshot.json 都被 include/读盘断言）⇒ 不算纯文档。
  if (file.startsWith("docs/contracts/")) return false;
  if (SAFE_PREFIXES.some((p) => file.startsWith(p))) return true;
  // 根级 markdown（README.md / AGENTS.md…）是纯文案；子目录里未列入 SAFE 树的
  // markdown 一律保守判代码面——「看起来像文档」不是证据，路径白名单才是。
  if (!file.includes("/") && file.endsWith(".md")) return true;
  return false;
}

// 审查可跳过面：比 docs-only 更窄——**排除 `.agents/skills/`**。
//
// 为什么单独一套口径：skills 是喂给 agent 的可执行契约（触发条件、步骤、硬底线），
// 改它等同于改 agent 行为，只是文件后缀恰好是 .md。把它算进「低价值文档」会让
// 最有杠杆的一类改动失去独立审查。
const REVIEW_SKIP_PREFIXES = ["docs/", "backlog/", "openspec/", ".agents/notes/"];

// agent 自动加载的**治理契约**文档：虽然是 .md，但改它等于改 agent 行为，与 `.agents/skills/`
// 同等级，必须审查。判定依据是「谁会自动读它」，不是扩展名。
//   - 根 `AGENTS.md`：常载 standing orders / 行为准则 / 全项目入口地图；
//   - `docs/AGENTS.md`：文档标准（tier 分类法、写作规则、防腐化自查表）；
//   - `docs/standards/`：工程 / 文档 / spec 三份编码前必读规范；
//   - `CLAUDE.md`：指向 `AGENTS.md` 的被跟踪软链，Claude 类 agent 的常载入口。
//     只改软链指向（不碰 `AGENTS.md`）同样能改变 agent 读到的指令，故必须单独登记。
//
// **为什么按 basename 全深度匹配，而不是列几条精确路径**：
// `AGENTS.md` / `CLAUDE.md` 是 agent 的**递归**约定——Claude Code / Codex 会加载工作区内
// 任一层的 `AGENTS.md` / `CLAUDE.md` / `.claude/CLAUDE.md`，不只根目录那一份。若只登记
// `AGENTS.md`、`docs/AGENTS.md`，那么 `docs/architecture/AGENTS.md`、
// `.agents/notes/CLAUDE.md` 这类「跳过前缀 + 常载文件名」的路径会被判可跳过：改它同样能
// 改 agent 行为，却不进任何审查（红线清单也不覆盖 `docs/**.md`）。
// 这违背本文件声明的不变量「判定依据是『谁会自动读它』，不是扩展名」。
//
// 代价是 `docs/` 下任意 `AGENTS.md` 都会被判必审——这是刻意保守：常载指令文件的杠杆
// 远高于普通文档，多审一份的成本远低于漏审一次。
// 与 crates/pony-tools/src/workspace_hotloader.rs 的 INSTRUCTION_CANDIDATES 对齐：
// 除基础候选外还含 **local overlay**（`AGENTS.local.md` / `CLAUDE.local.md`），
// 且覆盖层优先级**更高**（排基础候选之后加载 ⇒ 同目录内覆盖前者）。
// 漏掉它们等于给了一条「把指令写进 .local.md 让它覆盖 AGENTS.md」的绕过路径。
const REVIEW_ALWAYS_BASENAMES = [
  "agents.md",
  "claude.md",
  "agents.local.md",
  "claude.local.md",
];
const REVIEW_ALWAYS_PREFIXES = ["docs/standards/"];

function isReviewAlwaysRequired(file) {
  // 一律小写比较：Windows/macOS 文件系统大小写不敏感，`docs/agents.md` 与 `docs/AGENTS.md`
  // 是同一个文件；若用大小写敏感匹配，在 Linux 上提交 `docs/agents.md` 会被判可跳过，
  // 而 Windows/macOS 检出会把未审内容写到 agent 自动加载的 `AGENTS.md` 上
  // （与 U1/U2 已收口的「重命名绕过」同属白名单别名绕过）。
  const low = file.toLowerCase();
  const base = low.slice(low.lastIndexOf("/") + 1);
  return (
    REVIEW_ALWAYS_BASENAMES.includes(base) ||
    REVIEW_ALWAYS_PREFIXES.some((p) => low.startsWith(p))
  );
}

// 跳过面**只认文案类扩展名**：目录前缀本身不是证据。
// 反例（真实存在）：`docs/observability.yaml` 是可观测性声明真值源、`openspec/**/config.yaml`
// 是规格配置——它们落在文档目录里，但改它们会改门禁与运行时归属，不能算「低价值文档」。
const REVIEW_SKIP_EXTENSIONS = [".md", ".markdown", ".txt", ".jsonl"];

function isReviewSkippableFile(file) {
  if (UNSAFE_PREFIXES.some((p) => file.startsWith(p))) return false;
  // agent 常载治理契约优先于「目录 + 文案扩展名」的白名单。
  if (isReviewAlwaysRequired(file)) return false;
  // docs/contracts 是 Rust 测试的读盘事实源，与 isDocsOnlyFile 同口径排除。
  if (file.startsWith("docs/contracts/")) return false;
  const lowered = file.toLowerCase();
  const prose = REVIEW_SKIP_EXTENSIONS.some((ext) => lowered.endsWith(ext));
  if (REVIEW_SKIP_PREFIXES.some((p) => file.startsWith(p))) return prose;
  // 根级 markdown（README.md / AGENTS.md…）纯文案。
  if (!file.includes("/") && lowered.endsWith(".md")) return true;
  return false;
}

export function classifyFiles(files) {
  if (files.length === 0) {
    return {
      needs_rust: false,
      needs_frontend: false,
      needs_core: false,
      needs_tui: false,
      needs_cli: false,
      needs_tauri: false,
      // 空 diff 无需审查（没有东西可审）。
      needs_review: false,
      scope_reason: "empty-diff",
    };
  }

  let needs_rust = false;
  let needs_frontend = false;
  let needs_core = false;
  let needs_tui = false;
  let needs_cli = false;
  let needs_tauri = false;
  // 全部改动都落在「审查可跳过」面时，才不跑 LLM 审查；一条不满足就审。
  let allReviewSkippable = true;

  for (const file of files) {
    if (!isReviewSkippableFile(file)) allReviewSkippable = false;
    if (isDocsOnlyFile(file)) {
      continue;
    }

    // 纯前端面短路：不置 needs_rust，只置 needs_frontend。
    if (
      file.startsWith(FRONTEND_ONLY_PREFIX) &&
      !FRONTEND_ONLY_EXCLUDE_PREFIXES.some((p) => file.startsWith(p))
    ) {
      needs_frontend = true;
      continue;
    }

    needs_rust = true;

    if (GLOBAL_UNSAFE_PREFIXES.some((p) => file.startsWith(p))) {
      needs_frontend = true;
      needs_core = true;
      needs_tui = true;
      needs_cli = true;
      needs_tauri = true;
      continue;
    }

    if (FRONTEND_CODE_PREFIXES.some((p) => file.startsWith(p))) {
      needs_frontend = true;
      if (file.startsWith("tests/")) {
        needs_core = true;
        needs_tui = true;
        needs_cli = true;
        needs_tauri = true;
      }
      continue;
    }

    if (CORE_CRATE_PREFIXES.some((p) => file.startsWith(p))) {
      needs_core = true;
      needs_tui = true;
      needs_cli = true;
      needs_tauri = true;
      continue;
    }

    // Rust 侧测试直接读 docs/contracts 下的 schema 与 ts-contract 快照
    // （crates/pony-agent-core/tests/runtime_suite/{conformance,ts_contract_snapshot}.rs），
    // 故它不属于「只改 docs/ 就不用跑 Rust」的安全面。
    if (file.startsWith("docs/contracts/")) {
      needs_core = true;
      continue;
    }

    if (TEST_SUPPORT_PREFIXES.some((p) => file.startsWith(p))) {
      needs_core = true;
      needs_tui = true;
      needs_cli = true;
      continue;
    }

    if (TUI_PREFIXES.some((p) => file.startsWith(p))) {
      needs_tui = true;
      continue;
    }

    if (CLI_PREFIXES.some((p) => file.startsWith(p))) {
      needs_cli = true;
      continue;
    }

    if (TAURI_PREFIXES.some((p) => file.startsWith(p))) {
      needs_tauri = true;
      continue;
    }

    // 未在白/灰表列明的路径：fail-safe 跑全量
    needs_frontend = true;
    needs_core = true;
    needs_tui = true;
    needs_cli = true;
    needs_tauri = true;
  }

  return {
    needs_rust,
    needs_frontend,
    needs_core,
    needs_tui,
    needs_cli,
    needs_tauri,
    // LLM 审查面：用**自己的**更窄口径（见 isReviewSkippableFile），不复用 needs_rust——
    // `.agents/skills/` 对 Rust 是文档面，但它是给 agent 的可执行契约，改它即改行为，必须审。
    needs_review: !allReviewSkippable,
    scope_reason: needs_rust ? "code" : needs_frontend ? "frontend-only" : "docs-only",
  };
}

function parseArgs(argv) {
  const out = { base: "", head: "HEAD", json: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--base") out.base = argv[i + 1] ?? "";
    else if (arg === "--head") out.head = argv[i + 1] ?? "HEAD";
    else if (arg === "--json") out.json = true;
    else if (arg === "--help" || arg === "-h") out.help = true;
  }
  return out;
}

function resolveBase(base) {
  if (!base || /^0+$/.test(base)) return null;
  try {
    execFileSync("git", ["rev-parse", "--verify", "--quiet", `${base}^{commit}`], {
      stdio: "pipe",
    });
    return base;
  } catch {
    return null;
  }
}

function listChanged(base, head) {
  // `--no-renames` 是**门禁正确性**要求，不是风格选择：
  // git 默认开重命名检测（diff.renames=true, Git 2.9+），`git mv crates/x/src/lib.rs docs/x.md`
  // 只会输出目标路径 `docs/x.md` ⇒ 分类器看到的是纯文档改动，Rust 门与 LLM 审查同时被静默跳过。
  // 关掉检测后旧路径与新路径都出现，代码面那条照旧命中。
  // （同款理由见 scripts/pr-review.mjs 的红线检查：它已显式用 --no-renames 并有回归样本。）
  // `-c core.quotepath=false`：否则非 ASCII 路径被输出成 "docs/\344\270\255\346\226\207.md"
  // 这类八进制转义串，前缀/后缀匹配全部失效 ⇒ 纯中文文档 PR 退化为全量门（方向 fail-safe 但白跑）。
  const stdout = execFileSync(
    "git",
    ["-c", "core.quotepath=false", "diff", "--name-only", "--no-renames", base, head],
    { encoding: "utf8", stdio: ["pipe", "pipe", "pipe"] },
  );
  return stdout
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  if (args.help) {
    console.log("用法: node scripts/ci-scope.mjs --base <sha> [--head HEAD] [--json]");
    return;
  }

  let flags = {
    needs_rust: true,
    needs_frontend: true,
    needs_core: true,
    needs_tui: true,
    needs_cli: true,
    needs_tauri: true,
    needs_review: true,
    scope_reason: "no-base",
  };
  let changed = [];

  try {
    const base = resolveBase(args.base);
    if (base) {
      changed = listChanged(base, args.head);
      flags = classifyFiles(changed);
    }
  } catch (error) {
    // 上面契约第 2 条：任何意外都只降级为「跑全量」，不向上抛。
    flags = {
      needs_rust: true,
      needs_frontend: true,
      needs_core: true,
      needs_tui: true,
      needs_cli: true,
      needs_tauri: true,
      needs_review: true,
      scope_reason: `error:${error instanceof Error ? error.message : String(error)}`,
    };
  }

  if (args.json) {
    console.log(
      JSON.stringify({ ...flags, base: args.base, head: args.head, changed }, null, 2),
    );
  } else {
    console.log(`needs_rust=${flags.needs_rust}`);
    console.log(`needs_frontend=${flags.needs_frontend}`);
    console.log(`needs_core=${flags.needs_core}`);
    console.log(`needs_tui=${flags.needs_tui}`);
    console.log(`needs_cli=${flags.needs_cli}`);
    console.log(`needs_tauri=${flags.needs_tauri}`);
    console.log(`needs_review=${flags.needs_review}`);
    console.log(`scope_reason=${flags.scope_reason.replace(/\n/g, " ")}`);
  }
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
  process.exit(0);
}

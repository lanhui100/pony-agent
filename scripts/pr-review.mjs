#!/usr/bin/env node
/**
 * scripts/pr-review.mjs —— ponycli 无头 PR 审核与红线门禁统一入口。
 *
 * 职责：
 *   1) 读取 git diff（base..head）并对照 .github/redline-paths.txt 判定红线路径；
 *   2) 默认调用 `ponycli --provider ponyllm -m deepseek-free`（或经 --gateway 走直连网关）
 *      以只读无头模式执行 `.agents/skills/pr-review/SKILL.md`；
 *   3) 对输出 JSON 执行严格 Fail-Closed 校验（P0/P1 排序、字段完备、语义自洽）；
 *   4) 产出规范化 JSON 报告与可直贴 PR 的 Markdown 摘要。
 *
 * 退出码：
 *   0 = pass: true（可自动合并或进入 needs-human-approval）
 *   1 = pass: false（存在 P0/P1 blockers，需 Coding Agent 修复）
 *   2 = Fail-Closed 错误（ponycli 异常/超时、JSON 解析或 Schema 失败、参数/git 错误）
 */
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_PROVIDER = process.env.PONY_REVIEW_PROVIDER || "ponyllm";
const DEFAULT_MODEL = process.env.PONY_REVIEW_MODEL || "deepseek-free";
const DEFAULT_REDLINE_FILE = ".github/redline-paths.txt";
const DEFAULT_TIMEOUT_SECS = 300;
const VALID_LEVELS = new Set(["P0", "P1"]);

export function globToRegExp(pattern) {
  const normalized = pattern.replace(/\\/g, "/").trim();
  let regex = "^";
  let i = 0;
  while (i < normalized.length) {
    if (normalized[i] === "*" && normalized[i + 1] === "*") {
      if (normalized[i + 2] === "/") {
        regex += "(?:.*/)?";
        i += 3;
      } else {
        regex += ".*";
        i += 2;
      }
    } else if (normalized[i] === "*") {
      regex += "[^/]*";
      i += 1;
    } else if (normalized[i] === "?") {
      regex += "[^/]";
      i += 1;
    } else {
      regex += normalized[i].replace(/[.+^${}()|[\]\\]/g, "\\$&");
      i += 1;
    }
  }
  regex += "$";
  return new RegExp(regex);
}

export function loadRedlinePatterns(redlineFilePath) {
  if (!fs.existsSync(redlineFilePath)) {
    return [];
  }
  const content = fs.readFileSync(redlineFilePath, "utf8");
  return content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !line.startsWith("#"));
}

export function matchRedlinePaths(changedFiles, patterns) {
  const compiled = patterns.map((p) => ({ pattern: p, re: globToRegExp(p) }));
  const matched = [];
  for (const rawFile of changedFiles) {
    const file = rawFile.replace(/\\/g, "/").trim();
    if (!file) continue;
    if (compiled.some(({ re }) => re.test(file))) {
      matched.push(file);
    }
  }
  return matched;
}

export function extractJsonPayload(rawText) {
  if (typeof rawText !== "string" || rawText.trim().length === 0) {
    throw new Error("审核输出为空");
  }
  const trimmed = rawText.trim();
  const fenced = trimmed.match(/```(?:json)?\s*([\s\S]*?)\s*```/i);
  const candidate = fenced ? fenced[1].trim() : trimmed;
  try {
    return JSON.parse(candidate);
  } catch {
    const firstBrace = candidate.indexOf("{");
    const lastBrace = candidate.lastIndexOf("}");
    if (firstBrace >= 0 && lastBrace > firstBrace) {
      return JSON.parse(candidate.slice(firstBrace, lastBrace + 1));
    }
    throw new Error("无法从审核输出中解析合法 JSON");
  }
}

export function validateReviewReport(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new Error("审核报告必须是 JSON 对象");
  }
  if (typeof raw.pass !== "boolean") {
    throw new Error("缺少布尔字段 `pass`");
  }
  if (typeof raw.summary !== "string" || raw.summary.trim().length === 0) {
    throw new Error("缺少非空字符串字段 `summary`");
  }
  if (!Array.isArray(raw.blockers)) {
    throw new Error("缺少数组字段 `blockers`");
  }

  const normalizedBlockers = raw.blockers.map((item, idx) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw new Error(`blockers[${idx}] 必须是对象`);
    }
    const level = typeof item.level === "string" ? item.level.trim().toUpperCase() : "";
    if (!VALID_LEVELS.has(level)) {
      throw new Error(`blockers[${idx}].level 必须是 P0 或 P1，实际为 ${JSON.stringify(item.level)}`);
    }
    for (const field of ["at", "why", "fix", "verify"]) {
      if (typeof item[field] !== "string" || item[field].trim().length === 0) {
        throw new Error(`blockers[${idx}].${field} 必须是非空字符串`);
      }
    }
    return {
      level,
      at: item.at.trim(),
      why: item.why.trim(),
      fix: item.fix.trim(),
      verify: item.verify.trim(),
    };
  });

  if (raw.pass && normalizedBlockers.length > 0) {
    throw new Error("语义冲突：`pass=true` 时 `blockers` 必须为空数组");
  }
  if (!raw.pass && normalizedBlockers.length === 0) {
    throw new Error("语义冲突：`pass=false` 时 `blockers` 不能为空");
  }

  let normalizedNotes = [];
  if (raw.notes !== undefined) {
    if (!Array.isArray(raw.notes)) {
      throw new Error("`notes` 必须是字符串数组");
    }
    normalizedNotes = raw.notes.map((n, idx) => {
      if (typeof n !== "string") {
        throw new Error(`notes[${idx}] 必须是字符串`);
      }
      return n.trim();
    }).filter((n) => n.length > 0);
  }

  // P0 排在 P1 之前，指导 Coding Agent 优先修复根因
  normalizedBlockers.sort((a, b) => (a.level === b.level ? 0 : a.level === "P0" ? -1 : 1));

  return {
    pass: raw.pass,
    summary: raw.summary.trim(),
    blockers: normalizedBlockers,
    notes: normalizedNotes,
  };
}

export function extractReviewTextFromEnvelope(envelope) {
  if (!envelope || typeof envelope !== "object") {
    throw new Error("result-json 封套不是合法对象");
  }
  const candidates = [
    envelope.final_text,
    envelope.final_response,
    envelope.response,
    envelope.output,
    envelope.text,
    envelope.result?.final_text,
    envelope.result?.text,
  ];
  for (const text of candidates) {
    if (typeof text === "string" && text.trim().length > 0) {
      return text;
    }
  }
  throw new Error("result-json 封套中未找到最终答复文本");
}

export function buildPonycliArgs(opts) {
  const args = [];
  if (opts.gateway) {
    args.push("-g", opts.gateway);
  } else {
    args.push("--provider", opts.provider);
  }
  args.push(
    "-m",
    opts.model,
    "-w",
    opts.workspace,
    "--output-format",
    "jsonl",
    "--result-json",
    opts.resultJsonPath,
    "--permission-mode",
    "deny",
    "--timeout-secs",
    String(opts.timeoutSecs),
    "-p",
    opts.prompt,
  );
  return args;
}

export function buildReviewPrompt({ baseRef, headRef, changedFiles, redlineMatched }) {
  const fileList = changedFiles.length > 0
    ? changedFiles.map((f) => `- ${f}`).join("\n")
    : "- (空 diff)";
  const redlineHint = redlineMatched.length > 0
    ? `\n注意：本次改动命中红线路径（${redlineMatched.join(", ")}），请重点核查安全、权限、存储迁移或门禁自改风险。`
    : "";
  return [
    `请严格遵循项目内技能 \`.agents/skills/pr-review/SKILL.md\`，对 \`${baseRef}...${headRef}\` 的代码变更执行只读无头审核。`,
    `变更文件清单（共 ${changedFiles.length} 个）：\n${fileList}${redlineHint}`,
    `要求：`,
    `1. 自主结合变更复杂度与风险面决定单路速审或按正交维度并行派发只读子智能体对抗复核；`,
    `2. 严禁修改任何文件；`,
    `3. 最终回复必须只输出符合 SKILL.md 约定的单个 JSON 对象（pass / summary / blockers / notes），不要输出任何额外文字。`,
  ].join("\n\n");
}

export function renderMarkdownReport({ report, redlineMatched, mergeDecision, providerLabel, model }) {
  const badge = !report.pass
    ? "❌ CHANGES_REQUESTED"
    : redlineMatched.length > 0
      ? "⚠️ PASS (Needs Human Approval)"
      : "✅ PASS (Auto-Merge Eligible)";
  const lines = [
    `## ponycli PR 审核结论：${badge}`,
    "",
    `- **结论**：${report.summary}`,
    `- **合并判定**：\`${mergeDecision}\``,
    `- **审核模型**：\`${providerLabel} / ${model}\``,
  ];
  if (redlineMatched.length > 0) {
    lines.push(`- **命中红线路径**：${redlineMatched.map((f) => `\`${f}\``).join(", ")}`);
  }
  if (report.blockers.length > 0) {
    lines.push("", "### 阻断项（按 P0 → P1 排序）", "");
    for (const b of report.blockers) {
      lines.push(`- **[${b.level}]** \`${b.at}\``);
      lines.push(`  - **原因**：${b.why}`);
      lines.push(`  - **验收标准**：${b.fix}`);
      lines.push(`  - **验证命令**：\`${b.verify}\``);
    }
  }
  if (report.notes.length > 0) {
    lines.push("", "### 非阻断提示", "");
    for (const note of report.notes) {
      lines.push(`- ${note}`);
    }
  }
  return `${lines.join("\n")}\n`;
}

export function resolveMergeDecision(report, redlineMatched) {
  if (!report.pass) return "changes_requested";
  if (redlineMatched.length > 0) return "needs_human_approval";
  return "auto_merge";
}

function getChangedFiles(workspace, baseRef, headRef) {
  const out = execFileSync("git", ["diff", "--name-only", `${baseRef}...${headRef}`], {
    cwd: workspace,
    encoding: "utf8",
  });
  return out
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function resolvePonycliBin(explicitBin, workspace) {
  if (explicitBin) return explicitBin;
  if (process.env.PONYCLI_BIN) return process.env.PONYCLI_BIN;
  const candidates = [
    path.join(workspace, "target", "release", "ponycli"),
    path.join(workspace, "target", "debug", "ponycli"),
    path.join(REPO_ROOT, "target", "release", "ponycli"),
    path.join(REPO_ROOT, "target", "debug", "ponycli"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return "ponycli";
}

function parseArgs(argv) {
  const opts = {
    base: "origin/main",
    head: "HEAD",
    workspace: process.cwd(),
    provider: DEFAULT_PROVIDER,
    model: DEFAULT_MODEL,
    gateway: process.env.PONY_REVIEW_USE_GATEWAY === "1" ? (process.env.PONYLLM_GATEWAY_URL || "") : "",
    redlineFile: DEFAULT_REDLINE_FILE,
    ponycliBin: "",
    timeoutSecs: DEFAULT_TIMEOUT_SECS,
    outJson: "",
    outMarkdown: "",
    checkRedlineOnly: false,
    validateJson: "",
    githubOutput: "",
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const next = () => {
      i += 1;
      if (i >= argv.length) throw new Error(`参数 ${arg} 缺少值`);
      return argv[i];
    };
    switch (arg) {
      case "--base": opts.base = next(); break;
      case "--head": opts.head = next(); break;
      case "-w":
      case "--workspace": opts.workspace = path.resolve(next()); break;
      case "--provider": opts.provider = next(); break;
      case "-m":
      case "--model": opts.model = next(); break;
      case "-g":
      case "--gateway": opts.gateway = next(); break;
      case "--redline-file": opts.redlineFile = next(); break;
      case "--ponycli-bin": opts.ponycliBin = next(); break;
      case "--timeout-secs": opts.timeoutSecs = Number.parseInt(next(), 10); break;
      case "--out-json": opts.outJson = next(); break;
      case "--out-markdown": opts.outMarkdown = next(); break;
      case "--check-redline-only": opts.checkRedlineOnly = true; break;
      case "--validate-json": opts.validateJson = next(); break;
      case "--github-output": opts.githubOutput = next(); break;
      case "-h":
      case "--help":
        console.log(
          "Usage: node scripts/pr-review.mjs [--base origin/main] [--head HEAD] [-w <dir>]\n" +
          "  [--provider ponyllm] [-m deepseek-free] [-g <gateway-url>]\n" +
          "  [--timeout-secs 300] [--out-json <path>] [--out-markdown <path>]\n" +
          "  [--check-redline-only] [--validate-json <path>]",
        );
        process.exit(0);
      default:
        throw new Error(`未知参数: ${arg}`);
    }
  }
  return opts;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));

  if (opts.validateJson) {
    const raw = fs.readFileSync(opts.validateJson, "utf8");
    const validated = validateReviewReport(extractJsonPayload(raw));
    console.log(JSON.stringify(validated, null, 2));
    process.exit(validated.pass ? 0 : 1);
  }

  const redlinePath = path.isAbsolute(opts.redlineFile)
    ? opts.redlineFile
    : path.join(opts.workspace, opts.redlineFile);
  const patterns = loadRedlinePatterns(redlinePath);
  const changedFiles = getChangedFiles(opts.workspace, opts.base, opts.head);
  const redlineMatched = matchRedlinePaths(changedFiles, patterns);

  if (opts.checkRedlineOnly) {
    const payload = {
      base: opts.base,
      head: opts.head,
      changed_count: changedFiles.length,
      redline_hit: redlineMatched.length > 0,
      redline_matched: redlineMatched,
    };
    if (opts.githubOutput) {
      fs.appendFileSync(
        opts.githubOutput,
        `redline_hit=${payload.redline_hit}\nredline_count=${redlineMatched.length}\n`,
        "utf8",
      );
    }
    console.log(JSON.stringify(payload, null, 2));
    process.exit(0);
  }

  if (changedFiles.length === 0) {
    const report = { pass: true, summary: "空 diff，无代码变更需要审核", blockers: [], notes: [] };
    const mergeDecision = resolveMergeDecision(report, []);
    const output = { ...report, redline_matched: [], merge_decision: mergeDecision };
    if (opts.outJson) fs.writeFileSync(opts.outJson, `${JSON.stringify(output, null, 2)}\n`, "utf8");
    console.log(JSON.stringify(output, null, 2));
    process.exit(0);
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "pony-pr-review-"));
  const resultJsonPath = path.join(tmpDir, "ponycli-result.json");
  try {
    const prompt = buildReviewPrompt({
      baseRef: opts.base,
      headRef: opts.head,
      changedFiles,
      redlineMatched,
    });
    const cliArgs = buildPonycliArgs({
      provider: opts.provider,
      model: opts.model,
      gateway: opts.gateway,
      workspace: opts.workspace,
      resultJsonPath,
      timeoutSecs: opts.timeoutSecs,
      prompt,
    });
    const bin = resolvePonycliBin(opts.ponycliBin, opts.workspace);
    const run = spawnSync(bin, cliArgs, {
      cwd: opts.workspace,
      encoding: "utf8",
      maxBuffer: 16 * 1024 * 1024,
    });
    if (run.error) {
      throw new Error(`启动 ponycli 失败（${bin}）：${run.error.message}`);
    }
    if (run.status !== 0) {
      throw new Error(`ponycli 异常退出（exit=${run.status}）：${(run.stderr || "").slice(0, 500)}`);
    }
    if (!fs.existsSync(resultJsonPath)) {
      throw new Error("ponycli 未产出 --result-json 封套文件（Fail-Closed）");
    }
    const envelope = JSON.parse(fs.readFileSync(resultJsonPath, "utf8"));
    const replyText = extractReviewTextFromEnvelope(envelope);
    const report = validateReviewReport(extractJsonPayload(replyText));
    const mergeDecision = resolveMergeDecision(report, redlineMatched);
    const providerLabel = opts.gateway ? "gateway" : opts.provider;
    const finalPayload = {
      ...report,
      provider: providerLabel,
      model: opts.model,
      redline_matched: redlineMatched,
      merge_decision: mergeDecision,
    };
    if (opts.outJson) {
      fs.writeFileSync(opts.outJson, `${JSON.stringify(finalPayload, null, 2)}\n`, "utf8");
    }
    if (opts.outMarkdown) {
      const md = renderMarkdownReport({
        report,
        redlineMatched,
        mergeDecision,
        providerLabel,
        model: opts.model,
      });
      fs.writeFileSync(opts.outMarkdown, md, "utf8");
    }
    console.log(JSON.stringify(finalPayload, null, 2));
    process.exit(report.pass ? 0 : 1);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (err) {
    console.error(`[pr-review FAIL-CLOSED] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(2);
  }
}

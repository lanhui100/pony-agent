#!/usr/bin/env node
/**
 * scripts/pr-review-guidelines.mjs —— 跨 PR 审核阻断项聚合与 Coding Guideline 提案生成器。
 *
 * 职责：
 *   1) 从本地 JSON 快照（--input-json）或 GitHub PR 评论 API（--repo）提取内嵌的 `pony-review-json` 注释块；
 *   2) 按 blocker.pattern 统计跨不同 PR 的未通过阻断项（同一 PR 内多次评论仅计 1 次，且忽略 uncategorized）；
 *   3) 扫描规范目录（默认 docs/standards/pr-review-guidelines）排除已入库 pattern；
 *   4) 当同类错误在不同 PR 累计出现 >= --min-prs（默认 3）次且尚未入库时，生成包含反例、正例、验证命令与
 *      来源 PR 链接的 Coding Guideline Markdown 提案，可选自动落盘（--write）或发起人工审阅提案 PR（--open-pr）。
 */
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { extractEmbeddedReviewJson, normalizeBlockerPattern } from "./pr-review.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_GUIDELINES_DIR = "docs/standards/pr-review-guidelines";
const DEFAULT_MIN_PRS = 3;
const DEFAULT_MAX_PAGES = 5;
const UNCATEGORIZED_PATTERN = "uncategorized";
const LEVEL_RANK = { P0: 0, P1: 1 };

export function parsePositiveInt(flagName, rawValue, maxValue = 1000) {
  const str = String(rawValue ?? "").trim();
  if (!/^\d+$/.test(str)) {
    throw new Error(`${flagName} 必须是 1..${maxValue} 的整数，实际为 ${JSON.stringify(rawValue)}`);
  }
  const parsed = Number.parseInt(str, 10);
  if (parsed < 1 || parsed > maxValue) {
    throw new Error(`${flagName} 超出允许范围（1..${maxValue}），实际为 ${parsed}`);
  }
  return parsed;
}

export function extractPrNumberFromComment(comment) {
  if (Number.isInteger(comment?.pr_number) && comment.pr_number > 0) {
    return comment.pr_number;
  }
  const candidates = [comment?.pr_url, comment?.html_url, comment?.issue_url];
  for (const url of candidates) {
    if (typeof url !== "string") continue;
    const pullMatch = url.match(/\/(?:pull|issues)\/(\d+)(?:[#/?]|$)/);
    if (pullMatch) return Number.parseInt(pullMatch[1], 10);
  }
  return null;
}

export function normalizeCommentUrl(comment) {
  if (typeof comment?.comment_url === "string" && comment.comment_url.trim()) {
    return comment.comment_url.trim();
  }
  if (typeof comment?.html_url === "string" && comment.html_url.trim()) {
    return comment.html_url.trim();
  }
  return "";
}

export function normalizePrUrl(comment, prNumber) {
  if (typeof comment?.pr_url === "string" && comment.pr_url.trim()) {
    return comment.pr_url.trim();
  }
  if (typeof comment?.html_url === "string") {
    const base = comment.html_url.split("#")[0].trim();
    if (base.includes("/pull/")) return base;
  }
  return prNumber ? `#${prNumber}` : "";
}

export function parseReviewCommentsToLedger(comments) {
  if (!Array.isArray(comments)) {
    throw new Error("评论输入必须是数组");
  }
  const entries = [];
  for (const comment of comments) {
    if (!comment || typeof comment !== "object" || typeof comment.body !== "string") continue;
    const payload = extractEmbeddedReviewJson(comment.body);
    if (!payload || payload.pass !== false || !Array.isArray(payload.blockers)) continue;
    const prNumber = extractPrNumberFromComment(comment);
    if (!prNumber) continue;
    const prUrl = normalizePrUrl(comment, prNumber);
    const commentUrl = normalizeCommentUrl(comment);
    const createdAt = typeof comment.created_at === "string" ? comment.created_at : "";

    for (const blocker of payload.blockers) {
      if (!blocker || typeof blocker !== "object") continue;
      let pattern;
      try {
        pattern = normalizeBlockerPattern(blocker.pattern);
      } catch {
        continue;
      }
      if (!pattern || pattern === UNCATEGORIZED_PATTERN) continue;
      const level = blocker.level === "P0" ? "P0" : "P1";
      const at = typeof blocker.at === "string" ? blocker.at.trim() : "";
      const why = typeof blocker.why === "string" ? blocker.why.trim() : "";
      const fix = typeof blocker.fix === "string" ? blocker.fix.trim() : "";
      const verify = typeof blocker.verify === "string" ? blocker.verify.trim() : "";
      if (!at || !why || !fix || !verify) continue;
      entries.push({
        pattern,
        level,
        pr_number: prNumber,
        pr_url: prUrl,
        comment_url: commentUrl,
        created_at: createdAt,
        at,
        why,
        fix,
        verify,
      });
    }
  }
  return entries;
}

export function loadExistingGuidelinePatterns(guidelinesDir) {
  const existing = new Set();
  if (!guidelinesDir || !fs.existsSync(guidelinesDir)) return existing;
  for (const entry of fs.readdirSync(guidelinesDir, { withFileTypes: true })) {
    if (!entry.isFile() || !entry.name.endsWith(".md")) continue;
    const stem = entry.name.slice(0, -3);
    if (!["README", "INDEX"].includes(stem.toUpperCase())) {
      try {
        const normalizedStem = normalizeBlockerPattern(stem);
        if (normalizedStem && normalizedStem !== UNCATEGORIZED_PATTERN) {
          existing.add(normalizedStem);
        }
      } catch {
        // 忽略非 pattern 命名的说明文档
      }
    }
    const content = fs.readFileSync(path.join(guidelinesDir, entry.name), "utf8");
    const match = content.match(/^Pattern:\s*([^\r\n]+)$/im);
    if (match) {
      try {
        const normalizedMeta = normalizeBlockerPattern(match[1]);
        if (normalizedMeta && normalizedMeta !== UNCATEGORIZED_PATTERN) {
          existing.add(normalizedMeta);
        }
      } catch {
        // 忽略非法 Pattern 元数据行
      }
    }
  }
  return existing;
}

export function aggregateBlockerPatterns(
  ledgerEntries,
  { minPrCount = DEFAULT_MIN_PRS, existingPatterns = new Set() } = {},
) {
  const byPattern = new Map();
  for (const item of ledgerEntries) {
    if (!item || !item.pattern || item.pattern === UNCATEGORIZED_PATTERN) continue;
    let group = byPattern.get(item.pattern);
    if (!group) {
      group = {
        pattern: item.pattern,
        highest_level: item.level === "P0" ? "P0" : "P1",
        total_occurrences: 0,
        prsByNumber: new Map(),
        verifyCommands: new Set(),
      };
      byPattern.set(item.pattern, group);
    }
    group.total_occurrences += 1;
    if (LEVEL_RANK[item.level] < LEVEL_RANK[group.highest_level]) {
      group.highest_level = item.level;
    }
    group.verifyCommands.add(item.verify);
    // 同一 PR 若有多轮审核评论命中同一 pattern，保留最新一条（按 created_at 或出现顺序）作为代表样本
    const prev = group.prsByNumber.get(item.pr_number);
    if (!prev || (item.created_at && prev.created_at && item.created_at >= prev.created_at) || !prev.created_at) {
      group.prsByNumber.set(item.pr_number, item);
    }
  }

  const candidates = [];
  const alreadyDocumented = [];
  const belowThreshold = [];

  for (const group of byPattern.values()) {
    const distinctPrs = [...group.prsByNumber.values()].sort((a, b) => a.pr_number - b.pr_number);
    const summary = {
      pattern: group.pattern,
      highest_level: group.highest_level,
      distinct_pr_count: distinctPrs.length,
      total_occurrences: group.total_occurrences,
      verify_commands: [...group.verifyCommands],
      examples: distinctPrs.map((e) => ({
        pr_number: e.pr_number,
        pr_url: e.pr_url,
        comment_url: e.comment_url,
        level: e.level,
        at: e.at,
        why: e.why,
        fix: e.fix,
        verify: e.verify,
      })),
    };
    if (existingPatterns.has(group.pattern)) {
      alreadyDocumented.push(summary);
    } else if (distinctPrs.length >= minPrCount) {
      candidates.push(summary);
    } else {
      belowThreshold.push(summary);
    }
  }

  const sortGroups = (a, b) =>
    (LEVEL_RANK[a.highest_level] - LEVEL_RANK[b.highest_level]) ||
    (b.distinct_pr_count - a.distinct_pr_count) ||
    a.pattern.localeCompare(b.pattern);

  candidates.sort(sortGroups);
  alreadyDocumented.sort(sortGroups);
  belowThreshold.sort(sortGroups);

  return {
    min_pr_count: minPrCount,
    candidates,
    already_documented: alreadyDocumented,
    below_threshold: belowThreshold,
  };
}

export function renderGuidelineMarkdown(candidate) {
  const lines = [
    `# Coding Guideline: \`${candidate.pattern}\``,
    "",
    `Pattern: ${candidate.pattern}`,
    `Severity: ${candidate.highest_level}`,
    "Status: proposed",
    `Distinct-PRs: ${candidate.distinct_pr_count}`,
    "",
    "## 反例与根因（Anti-Pattern）",
    "",
  ];
  for (const ex of candidate.examples) {
    const prRef = ex.pr_url.startsWith("http") ? `[PR #${ex.pr_number}](${ex.pr_url})` : `PR #${ex.pr_number}`;
    lines.push(`- **[${ex.level}] ${prRef}** \`${ex.at}\``);
    lines.push(`  - 根因：${ex.why}`);
  }
  lines.push("", "## 正例与验收标准（Good Practice）", "");
  const seenFixes = new Set();
  for (const ex of candidate.examples) {
    if (seenFixes.has(ex.fix)) continue;
    seenFixes.add(ex.fix);
    lines.push(`- ${ex.fix}`);
  }
  lines.push("", "## 验证命令（Verification）", "");
  for (const cmd of candidate.verify_commands) {
    lines.push(`- \`${cmd}\``);
  }
  lines.push("", "## 来源 PR（Source Evidence）", "");
  for (const ex of candidate.examples) {
    const prLink = ex.pr_url.startsWith("http") ? `[PR #${ex.pr_number}](${ex.pr_url})` : `PR #${ex.pr_number}`;
    const commentLink = ex.comment_url.startsWith("http") ? ` ([审核评论](${ex.comment_url}))` : "";
    lines.push(`- ${prLink}${commentLink}`);
  }
  lines.push("");
  return lines.join("\n");
}

export function writeGuidelineProposals(candidates, guidelinesDir, { dryRun = false } = {}) {
  const written = [];
  const resolvedDir = path.resolve(guidelinesDir);
  if (!dryRun && candidates.length > 0) {
    fs.mkdirSync(resolvedDir, { recursive: true });
  }
  for (const candidate of candidates) {
    const safePattern = normalizeBlockerPattern(candidate?.pattern);
    if (!safePattern || safePattern === UNCATEGORIZED_PATTERN) {
      throw new Error(`拒绝写入非法 pattern 的规范文件：${JSON.stringify(candidate?.pattern)}`);
    }
    const filePath = path.resolve(resolvedDir, `${safePattern}.md`);
    if (!filePath.startsWith(`${resolvedDir}${path.sep}`)) {
      throw new Error(`规范文件路径越界（Fail-Closed）：${filePath}`);
    }
    if (!dryRun) {
      fs.writeFileSync(filePath, renderGuidelineMarkdown({ ...candidate, pattern: safePattern }), "utf8");
    }
    written.push({ pattern: safePattern, file_path: filePath });
  }
  return written;
}

async function fetchRepoPrComments({ repo, token, maxPages, trustedAuthors = new Set(['github-actions[bot]']) }) {
  const comments = [];
  for (let page = 1; page <= maxPages; page += 1) {
    const url = `https://api.github.com/repos/${repo}/issues/comments?sort=updated&direction=desc&per_page=100&page=${page}`;
    const headers = {
      Accept: "application/vnd.github+json",
      "User-Agent": "pony-agent-pr-review-guidelines",
    };
    if (token) headers.Authorization = `Bearer ${token}`;
    const resp = await fetch(url, { headers });
    if (!resp.ok) {
      throw new Error(`GitHub API 请求失败（HTTP ${resp.status}）：${url}`);
    }
    const batch = await resp.json();
    if (!Array.isArray(batch) || batch.length === 0) break;
    for (const item of batch) {
      if (typeof item?.html_url !== "string" || !item.html_url.includes("/pull/")) continue;
      const login = item?.user?.login;
      if (trustedAuthors && trustedAuthors.size > 0 && !trustedAuthors.has(login)) continue;
      comments.push(item);
    }
    if (batch.length < 100) break;
  }
  return comments;
}

async function openGuidelineProposalPr({ repo, token, workspace, baseBranch, writtenFiles }) {
  if (!token) {
    throw new Error("--open-pr 需要设置 GITHUB_TOKEN 或 GH_TOKEN");
  }
  const dateTag = new Date().toISOString().slice(0, 10);
  const branchName = `chore/pr-review-guidelines-${dateTag}-${Date.now().toString(36).slice(-4)}`;
  const git = (...args) => execFileSync("git", args, { cwd: workspace, encoding: "utf8" });
  git("checkout", "-b", branchName);
  git("add", ...writtenFiles.map((w) => w.file_path));
  const patterns = writtenFiles.map((w) => w.pattern).join(", ");
  git("commit", "-m", `docs(standards): propose coding guidelines from repeated PR blockers (${patterns})`, "--", ...writtenFiles.map((w) => w.file_path));
  try {
    execFileSync("git", ["push", "-u", "origin", branchName], {
      cwd: workspace,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        ...process.env,
        GIT_CONFIG_COUNT: "1",
        GIT_CONFIG_KEY_0: `url.https://x-access-token:${token}@github.com/.insteadOf`,
        GIT_CONFIG_VALUE_0: "https://github.com/",
      },
    });
  } catch (err) {
    const safeMsg = String(err instanceof Error ? err.message : err).replaceAll(token, "***");
    throw new Error(`推送提案分支 ${branchName} 失败：${safeMsg}`);
  }
  const resp = await fetch(`https://api.github.com/repos/${repo}/pulls`, {
    method: "POST",
    headers: {
      Accept: "application/vnd.github+json",
      Authorization: `Bearer ${token}`,
      "Content-Type": "application/json",
      "User-Agent": "pony-agent-pr-review-guidelines",
    },
    body: JSON.stringify({
      title: `docs(standards): propose PR review coding guidelines (${patterns})`,
      head: branchName,
      base: baseBranch,
      body: [
        "## Summary",
        `自动聚合跨 PR 重复出现的阻断项（pattern: ${writtenFiles.map((w) => `\`${w.pattern}\``).join(", ")}），生成 Coding Guideline 提案供人工审阅合入。`,
        "",
        "## Proposed Guidelines",
        ...writtenFiles.map((w) => `- \`${path.relative(workspace, w.file_path)}\``),
      ].join("\n"),
    }),
  });
  if (!resp.ok) {
    throw new Error(`创建提案 PR 失败（HTTP ${resp.status}）`);
  }
  return resp.json();
}

function parseArgs(argv) {
  const opts = {
    inputJson: "",
    repo: process.env.GITHUB_REPOSITORY || "",
    baseBranch: "main",
    workspace: REPO_ROOT,
    guidelinesDir: DEFAULT_GUIDELINES_DIR,
    minPrs: DEFAULT_MIN_PRS,
    maxPages: DEFAULT_MAX_PAGES,
    write: false,
    openPr: false,
    outJson: "",
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const next = () => {
      i += 1;
      if (i >= argv.length) throw new Error(`参数 ${arg} 缺少值`);
      return argv[i];
    };
    switch (arg) {
      case "--input-json": opts.inputJson = next(); break;
      case "--repo": opts.repo = next(); break;
      case "--base": opts.baseBranch = next(); break;
      case "-w":
      case "--workspace": opts.workspace = path.resolve(next()); break;
      case "--guidelines-dir": opts.guidelinesDir = next(); break;
      case "--min-prs": opts.minPrs = parsePositiveInt("--min-prs", next(), 100); break;
      case "--max-pages": opts.maxPages = parsePositiveInt("--max-pages", next(), 50); break;
      case "--write": opts.write = true; break;
      case "--open-pr": opts.openPr = true; opts.write = true; break;
      case "--out-json": opts.outJson = next(); break;
      case "-h":
      case "--help":
        console.log(
          "Usage: node scripts/pr-review-guidelines.mjs [--input-json <path> | --repo <owner/name>]\n" +
          "  [--guidelines-dir docs/standards/pr-review-guidelines] [--min-prs 3] [--max-pages 5]\n" +
          "  [--write] [--open-pr] [--base main] [--out-json <path>]",
        );
        process.exit(0);
      default:
        throw new Error(`未知参数: ${arg}`);
    }
  }
  if (!opts.inputJson && !opts.repo) {
    throw new Error("必须指定 --input-json <path> 或 --repo <owner/name>");
  }
  if (opts.repo && !/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(opts.repo)) {
    throw new Error(`--repo 格式非法，应为 owner/name，实际为 ${JSON.stringify(opts.repo)}`);
  }
  if (opts.openPr && !opts.repo) {
    throw new Error("--open-pr 必须配合 --repo <owner/name> 使用");
  }
  return opts;
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const token = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || "";
  const comments = opts.inputJson
    ? JSON.parse(fs.readFileSync(opts.inputJson, "utf8"))
    : await fetchRepoPrComments({ repo: opts.repo, token, maxPages: opts.maxPages });

  const guidelinesDir = path.isAbsolute(opts.guidelinesDir)
    ? opts.guidelinesDir
    : path.join(opts.workspace, opts.guidelinesDir);
  const existingPatterns = loadExistingGuidelinePatterns(guidelinesDir);
  const ledger = parseReviewCommentsToLedger(comments);
  const summary = aggregateBlockerPatterns(ledger, {
    minPrCount: opts.minPrs,
    existingPatterns,
  });
  const written = writeGuidelineProposals(summary.candidates, guidelinesDir, {
    dryRun: !opts.write,
  });

  let createdPr = null;
  if (opts.openPr && written.length > 0) {
    const pr = await openGuidelineProposalPr({
      repo: opts.repo,
      token,
      workspace: opts.workspace,
      baseBranch: opts.baseBranch,
      writtenFiles: written,
    });
    createdPr = { number: pr.number, url: pr.html_url };
  }

  const output = {
    ...summary,
    planned_files: written,
    written_files: opts.write ? written : [],
    dry_run: !opts.write,
    created_pr: createdPr,
  };
  if (opts.outJson) {
    fs.writeFileSync(opts.outJson, `${JSON.stringify(output, null, 2)}\n`, "utf8");
  }
  console.log(JSON.stringify(output, null, 2));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(`[pr-review-guidelines ERROR] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(2);
  });
}

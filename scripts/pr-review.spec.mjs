#!/usr/bin/env node
/**
 * scripts/pr-review.spec.mjs —— pr-review.mjs 契约与正负样本自检。
 */
import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  buildPonycliArgs,
  extractJsonPayload,
  loadRedlinePatterns,
  matchRedlinePaths,
  renderMarkdownReport,
  resolveMergeDecision,
  validateReviewReport,
} from "./pr-review.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

// 1. 合法 PASS 样本
{
  const report = validateReviewReport({
    pass: true,
    summary: "契约、逻辑与测试均通过",
    blockers: [],
    notes: ["可顺手合并重复常量"],
  });
  assert.equal(report.pass, true);
  assert.equal(report.blockers.length, 0);
  assert.deepEqual(report.notes, ["可顺手合并重复常量"]);
  assert.equal(resolveMergeDecision(report, []), "auto_merge");
  assert.equal(
    resolveMergeDecision(report, [".github/workflows/ci.yml"]),
    "needs_human_approval",
  );
}

// 2. 合法 CHANGES_REQUESTED 样本 + P0 自动排在 P1 前
{
  const raw = extractJsonPayload([
    "```json",
    JSON.stringify({
      pass: false,
      summary: "存在 1 项 P0 与 1 项 P1",
      blockers: [
        {
          level: "P1",
          at: "crates/pony-cli/src/lib.rs:42 (parse_cli_args)",
          why: "缺少边界单测",
          fix: "补充非法参数用例",
          verify: "cargo test -p pony-cli --lib",
        },
        {
          level: "P0",
          at: "crates/pony-cli/src/main.rs:412 (run_maintenance)",
          why: "未知子命令返回退出码 1",
          fix: "改为退出码 2",
          verify: "cargo test -p pony-cli --test cli_suite",
        },
      ],
    }),
    "```",
  ].join("\n"));
  const report = validateReviewReport(raw);
  assert.equal(report.pass, false);
  assert.equal(report.blockers.length, 2);
  assert.equal(report.blockers[0].level, "P0");
  assert.equal(report.blockers[1].level, "P1");
  assert.equal(resolveMergeDecision(report, []), "changes_requested");

  const md = renderMarkdownReport({
    report,
    redlineMatched: [],
    mergeDecision: "changes_requested",
    providerLabel: "ponyllm",
    model: "deepseek-free",
  });
  assert.match(md, /CHANGES_REQUESTED/);
  assert.match(md, /ponyllm \/ deepseek-free/);
  assert.match(md, /\*\*\[P0\]\*\*/);
}

// 3. 负样本：Fail-Closed 拒绝语义冲突、非法级别、缺字段与损坏 JSON
{
  assert.throws(
    () => validateReviewReport({
      pass: true,
      summary: "自相矛盾",
      blockers: [{ level: "P1", at: "a.rs:1", why: "x", fix: "y", verify: "z" }],
    }),
    /语义冲突/,
  );
  assert.throws(
    () => validateReviewReport({ pass: false, summary: "无阻断项却不通过", blockers: [] }),
    /语义冲突/,
  );
  assert.throws(
    () => validateReviewReport({
      pass: false,
      summary: "P2 不能进 blockers",
      blockers: [{ level: "P2", at: "a.rs:1", why: "x", fix: "y", verify: "z" }],
    }),
    /P0 或 P1/,
  );
  assert.throws(
    () => validateReviewReport({
      pass: false,
      summary: "缺少 verify",
      blockers: [{ level: "P0", at: "a.rs:1", why: "x", fix: "y" }],
    }),
    /verify/,
  );
  assert.throws(() => extractJsonPayload("not valid json at all"), /无法从审核输出中解析合法 JSON/);
}

// 4. 红线路径命中检测
{
  const patterns = loadRedlinePatterns(path.join(REPO_ROOT, ".github", "redline-paths.txt"));
  assert.ok(patterns.length >= 5, "红线规则不应为空");
  const hits = matchRedlinePaths(
    [
      "crates/pony-cli/src/format_text.rs",
      ".github/workflows/ci.yml",
      "crates/pony-tools/src/path_permission.rs",
      "crates/pony-storage/src/migrations.rs",
      "scripts/pr-review.mjs",
      "docs/guide.md",
    ],
    patterns,
  );
  assert.deepEqual(hits, [
    ".github/workflows/ci.yml",
    "crates/pony-tools/src/path_permission.rs",
    "crates/pony-storage/src/migrations.rs",
    "scripts/pr-review.mjs",
  ]);
}

// 5. ponycli 参数装配（默认 ponyllm/deepseek-free 与网关模式互斥）
{
  const providerArgs = buildPonycliArgs({
    provider: "ponyllm",
    model: "deepseek-free",
    gateway: "",
    workspace: "/tmp/ws",
    resultJsonPath: "/tmp/r.json",
    timeoutSecs: 300,
    prompt: "review",
  });
  assert.ok(providerArgs.includes("--provider"));
  assert.ok(providerArgs.includes("ponyllm"));
  assert.ok(providerArgs.includes("deepseek-free"));
  assert.ok(!providerArgs.includes("-g"));

  const gatewayArgs = buildPonycliArgs({
    provider: "ponyllm",
    model: "deepseek-free",
    gateway: "https://gw.example.com",
    workspace: "/tmp/ws",
    resultJsonPath: "/tmp/r.json",
    timeoutSecs: 300,
    prompt: "review",
  });
  assert.ok(gatewayArgs.includes("-g"));
  assert.ok(!gatewayArgs.includes("--provider"));
}

console.log("pr-review.spec.mjs: ALL PASS");

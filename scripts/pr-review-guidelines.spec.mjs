#!/usr/bin/env node
/**
 * scripts/pr-review-guidelines.spec.mjs —— 跨 PR 审核阻断项聚合与 Coding Guideline 提案生成器测试。
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { renderMarkdownReport, validateReviewReport } from "./pr-review.mjs";
import {
  aggregateBlockerPatterns,
  extractPrNumberFromComment,
  loadExistingGuidelinePatterns,
  parseReviewCommentsToLedger,
  renderGuidelineMarkdown,
  writeGuidelineProposals,
} from "./pr-review-guidelines.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SCRIPT = path.join(REPO_ROOT, "scripts", "pr-review-guidelines.mjs");

function makeComment({ prNumber, commentId, createdAt, report, mergeDecision = "changes_requested" }) {
  const validated = validateReviewReport(report);
  const body = renderMarkdownReport({
    report: validated,
    redlineMatched: [],
    mergeDecision,
    providerLabel: "ponyllm",
    model: "deepseek-free",
  });
  return {
    id: commentId,
    pr_number: prNumber,
    html_url: `https://github.com/lanhui100/pony-agent/pull/${prNumber}#issuecomment-${commentId}`,
    issue_url: `https://api.github.com/repos/lanhui100/pony-agent/issues/${prNumber}`,
    created_at: createdAt,
    body,
  };
}

// 1. PR 号提取（含 pr_number / html_url / issue_url）
{
  assert.equal(extractPrNumberFromComment({ pr_number: 42 }), 42);
  assert.equal(
    extractPrNumberFromComment({ html_url: "https://github.com/org/repo/pull/276#issuecomment-1" }),
    276,
  );
  assert.equal(
    extractPrNumberFromComment({ issue_url: "https://api.github.com/repos/org/repo/issues/267" }),
    267,
  );
  assert.equal(extractPrNumberFromComment({ body: "no url" }), null);
}

// 2. 跨 PR 聚合、同 PR 去重、uncategorized 过滤、pass 忽略、已入库排除与 P0 优先排序
{
  const comments = [
    // 普通人工评论（无 pony-review-json）应被忽略
    {
      id: 1,
      html_url: "https://github.com/lanhui100/pony-agent/pull/100#issuecomment-1",
      created_at: "2026-12-10T01:00:00Z",
      body: "LGTM!",
    },
    // PASS 评论应被忽略
    makeComment({
      prNumber: 101,
      commentId: 2,
      createdAt: "2026-12-10T02:00:00Z",
      mergeDecision: "auto_merge",
      report: { pass: true, summary: "all good", blockers: [], notes: [] },
    }),
    // pattern-a 在 3 个不同 PR（102, 103, 104）各出现，且在 PR 102 出现 2 轮（应仅计 3 个 distinct PR，总计 4 次）
    makeComment({
      prNumber: 102,
      commentId: 3,
      createdAt: "2026-12-11T01:00:00Z",
      report: {
        pass: false,
        summary: "round 1",
        blockers: [
          {
            level: "P1",
            pattern: "Quiet_Timeout_Null_Reason",
            at: "scripts/pr-review.mjs:310",
            why: "round 1 old reason",
            fix: "回退到 envelope.status 与 exit_code",
            verify: "node scripts/pr-review.spec.mjs",
          },
          {
            level: "P1",
            // 缺省 pattern -> uncategorized，不得参与聚合晋升
            at: "scripts/other.mjs:10",
            why: "misc issue",
            fix: "fix misc",
            verify: "node scripts/pr-review.spec.mjs",
          },
        ],
      },
    }),
    makeComment({
      prNumber: 102,
      commentId: 4,
      createdAt: "2026-12-11T02:00:00Z",
      report: {
        pass: false,
        summary: "round 2",
        blockers: [
          {
            level: "P0",
            pattern: "quiet-timeout-null-reason",
            at: "scripts/pr-review.mjs:312",
            why: "round 2 latest reason",
            fix: "回退到 envelope.status 与 exit_code",
            verify: "node scripts/pr-review.spec.mjs",
          },
        ],
      },
    }),
    makeComment({
      prNumber: 103,
      commentId: 5,
      createdAt: "2026-12-12T01:00:00Z",
      report: {
        pass: false,
        summary: "pr 103",
        blockers: [
          {
            level: "P1",
            pattern: "quiet-timeout-null-reason",
            at: "scripts/runner.mjs:88",
            why: "quiet 下未读取 envelope.status",
            fix: "提取 envelope.status 与 turn_id",
            verify: "npm test",
          },
        ],
      },
    }),
    makeComment({
      prNumber: 104,
      commentId: 6,
      createdAt: "2026-12-13T01:00:00Z",
      report: {
        pass: false,
        summary: "pr 104",
        blockers: [
          {
            level: "P1",
            pattern: "quiet-timeout-null-reason",
            at: "crates/pony-cli/src/main.rs:540",
            why: "timeout 分支未填充 failure_reason",
            fix: "确保 timeout 终态具备可诊断信息",
            verify: "cargo test -p pony-cli",
          },
        ],
      },
    }),
    // pattern-b 在同一个 PR 200 出现 3 次 -> distinct_pr_count 必须为 1（不达标）
    ...[1, 2, 3].map((round) =>
      makeComment({
        prNumber: 200,
        commentId: 10 + round,
        createdAt: `2026-12-13T0${round}:00:00Z`,
        report: {
          pass: false,
          summary: `same pr round ${round}`,
          blockers: [
            {
              level: "P0",
              pattern: "same-pr-repeated-only",
              at: `a.rs:${round}`,
              why: "same pr only",
              fix: "fix once",
              verify: "cargo test",
            },
          ],
        },
      }),
    ),
    // pattern-c 在 3 个不同 PR 出现，但已在 existingPatterns 中 -> 归入 already_documented
    ...[301, 302, 303].map((pr) =>
      makeComment({
        prNumber: pr,
        commentId: 100 + pr,
        createdAt: "2026-12-14T01:00:00Z",
        report: {
          pass: false,
          summary: `already doc pr ${pr}`,
          blockers: [
            {
              level: "P1",
              pattern: "already-documented-pattern",
              at: "b.rs:1",
              why: "known issue",
              fix: "follow doc",
              verify: "cargo test",
            },
          ],
        },
      }),
    ),
  ];

  const ledger = parseReviewCommentsToLedger(comments);
  assert.ok(ledger.every((e) => e.pattern !== "uncategorized"), "uncategorized 不得进入账本");

  const agg = aggregateBlockerPatterns(ledger, {
    minPrCount: 3,
    existingPatterns: new Set(["already-documented-pattern"]),
  });
  assert.equal(agg.candidates.length, 1);
  assert.equal(agg.candidates[0].pattern, "quiet-timeout-null-reason");
  assert.equal(agg.candidates[0].highest_level, "P0");
  assert.equal(agg.candidates[0].distinct_pr_count, 3);
  assert.equal(agg.candidates[0].total_occurrences, 4);
  assert.deepEqual(
    agg.candidates[0].examples.map((e) => e.pr_number),
    [102, 103, 104],
  );
  // 同 PR 多轮应保留最新一轮（PR 102 的 round 2）
  assert.equal(agg.candidates[0].examples[0].why, "round 2 latest reason");

  assert.equal(agg.already_documented.length, 1);
  assert.equal(agg.already_documented[0].pattern, "already-documented-pattern");

  assert.equal(agg.below_threshold.length, 1);
  assert.equal(agg.below_threshold[0].pattern, "same-pr-repeated-only");
  assert.equal(agg.below_threshold[0].distinct_pr_count, 1);

  const md = renderGuidelineMarkdown(agg.candidates[0]);
  assert.match(md, /^# Coding Guideline: `quiet-timeout-null-reason`/m);
  assert.match(md, /^Pattern: quiet-timeout-null-reason$/m);
  assert.match(md, /^Severity: P0$/m);
  assert.match(md, /## 反例与根因/);
  assert.match(md, /## 正例与验收标准/);
  assert.match(md, /## 验证命令/);
  assert.match(md, /## 来源 PR/);
  assert.match(md, /\[PR #102\]\(https:\/\/github\.com\/lanhui100\/pony-agent\/pull\/102\)/);
  assert.match(md, /\[PR #103\]/);
  assert.match(md, /\[PR #104\]/);
}

// 3. loadExistingGuidelinePatterns（文件名 + Pattern 元数据）与 CLI 端到端 --input-json --write
{
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "pr-review-guidelines-e2e-"));
  try {
    const guidelinesDir = path.join(tmpDir, "guidelines");
    fs.mkdirSync(guidelinesDir, { recursive: true });
    fs.writeFileSync(path.join(guidelinesDir, "README.md"), "# Index\n", "utf8");
    fs.writeFileSync(path.join(guidelinesDir, "existing-by-name.md"), "# Doc\n", "utf8");
    fs.writeFileSync(
      path.join(guidelinesDir, "custom-doc.md"),
      "# Custom\nPattern: existing-by-meta\n",
      "utf8",
    );

    const existing = loadExistingGuidelinePatterns(guidelinesDir);
    assert.ok(existing.has("existing-by-name"));
    assert.ok(existing.has("existing-by-meta"));
    assert.ok(!existing.has("readme"));

    const inputComments = [201, 202, 203].flatMap((pr) => [
      makeComment({
        prNumber: pr,
        commentId: pr * 10 + 1,
        createdAt: "2026-12-14T01:00:00Z",
        report: {
          pass: false,
          summary: `pr ${pr}`,
          blockers: [
            {
              level: "P1",
              pattern: "missing-regression-test",
              at: `src/f${pr}.rs:10`,
              why: "修复边界缺陷未补回归单测",
              fix: "为每个修复补充最小可复现回归单测",
              verify: "cargo test --workspace",
            },
            {
              level: "P1",
              pattern: "existing-by-meta",
              at: `src/g${pr}.rs:20`,
              why: "已入库规范不应重复生成",
              fix: "遵循已有规范",
              verify: "cargo test",
            },
          ],
        },
      }),
    ]);

    const inputPath = path.join(tmpDir, "comments.json");
    const outJson = path.join(tmpDir, "agg.json");
    fs.writeFileSync(inputPath, JSON.stringify(inputComments, null, 2), "utf8");

    // 3a. Dry-run 默认不落盘
    const dryRun = spawnSync(
      process.execPath,
      [SCRIPT, "--input-json", inputPath, "--guidelines-dir", guidelinesDir, "--min-prs", "3"],
      { encoding: "utf8" },
    );
    assert.equal(dryRun.status, 0, dryRun.stderr);
    const dryPayload = JSON.parse(dryRun.stdout);
    assert.equal(dryPayload.dry_run, true);
    assert.equal(dryPayload.written_files.length, 0);
    assert.equal(dryPayload.planned_files.length, 1);
    assert.equal(dryPayload.candidates.length, 1);
    assert.equal(dryPayload.candidates[0].pattern, "missing-regression-test");
    assert.equal(fs.existsSync(path.join(guidelinesDir, "missing-regression-test.md")), false);

    // 3b. --write 落盘生成提案文件，二次运行应自动识别为 already_documented
    const writeRun = spawnSync(
      process.execPath,
      [SCRIPT, "--input-json", inputPath, "--guidelines-dir", guidelinesDir, "--min-prs", "3", "--write", "--out-json", outJson],
      { encoding: "utf8" },
    );
    assert.equal(writeRun.status, 0, writeRun.stderr);
    const writtenPath = path.join(guidelinesDir, "missing-regression-test.md");
    assert.equal(fs.existsSync(writtenPath), true);
    assert.match(fs.readFileSync(writtenPath, "utf8"), /Pattern: missing-regression-test/);
    assert.equal(JSON.parse(fs.readFileSync(outJson, "utf8")).written_files.length, 1);

    const secondRun = spawnSync(
      process.execPath,
      [SCRIPT, "--input-json", inputPath, "--guidelines-dir", guidelinesDir, "--min-prs", "3"],
      { encoding: "utf8" },
    );
    assert.equal(secondRun.status, 0, secondRun.stderr);
    const secondPayload = JSON.parse(secondRun.stdout);
    assert.equal(secondPayload.candidates.length, 0);
    assert.equal(secondPayload.already_documented.length, 2);

    // writeGuidelineProposals dryRun 与非法 pattern 拒绝单测
    const dryWritten = writeGuidelineProposals(dryPayload.candidates, guidelinesDir, { dryRun: true });
    assert.equal(dryWritten.length, 1);
    assert.throws(
      () => writeGuidelineProposals([{ pattern: "uncategorized", highest_level: "P1", distinct_pr_count: 3, verify_commands: [], examples: [] }], guidelinesDir, { dryRun: true }),
      /拒绝写入非法 pattern/,
    );
    assert.throws(
      () => writeGuidelineProposals([{ pattern: "!!!", highest_level: "P1", distinct_pr_count: 3, verify_commands: [], examples: [] }], guidelinesDir, { dryRun: true }),
      /长度必须在 2\.\.64/,
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

console.log("pr-review-guidelines.spec.mjs: ALL PASS");

#!/usr/bin/env node
// 核心 UI 组件覆盖率护栏（基于全量 test:coverage 产出的 coverage-summary.json）。
//
// 设计依据（ADR 2026-12-16-ci-pipeline-time-economics-and-windows-split §5）：
//   1. 原 `npm run test:ui-guard` 在 CI 中会二次启动 Vitest 重跑 4 个 spec，且旧阈值（80/85/79/71）
//      是基于 4-spec subset 标定的；在 193-spec 全量覆盖率下若沿用旧阈值会被稀释放水。
//   2. 本脚本直接消费 `coverage/vitest/coverage-summary.json`，执行双重防稀释校验：
//      - 6 文件聚合底线（2026-12-16 全量实测 83.11 / 86.53 / 81.93 / 75.26，向下取整为 83/86/81/75）；
//      - 2 个并回全量口径的核心 composable 单文件底线，防止被 App.vue/HomeWorkspace.vue 高覆盖率稀释。
//   3. 严格 fail-closed：文件缺失、JSON 损坏/非对象、任一受管文件缺席/歧义匹配、聚合 total===0、
//      或受管 composable lines/statements total===0 均 exit 1；阈值判定采用精确分数比较（不四舍五入）。

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const UI_GUARD_FILES = [
  "src/App.vue",
  "src/components/HomeWorkspace.vue",
  "src/components/home-workspace/useWorkspaceTurnEvents.ts",
  "src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts",
  "src/components/HomeSessionSidebar.vue",
  "src/stores/runtime.ts",
];

// 2026-12-16 193-spec 全量实测：lines 83.11%, functions 86.53%, statements 81.93%, branches 75.26%
export const AGGREGATE_THRESHOLDS = {
  lines: 83,
  functions: 86,
  statements: 81,
  branches: 75,
};

// 2026-12-16 193-spec 单文件实测向下取整：
//   useWorkspaceTurnEvents.ts: lines 82.64%, functions 87.75%, statements 81.56%, branches 75.00%
//   useWorkspaceCommandsAndShortcuts.ts: lines 75.00%, functions 92.30%, statements 75.10%, branches 71.70%
export const PER_FILE_FLOORS = {
  "src/components/home-workspace/useWorkspaceTurnEvents.ts": {
    lines: 82,
    functions: 87,
    statements: 81,
    branches: 75,
  },
  "src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts": {
    lines: 75,
    functions: 92,
    statements: 75,
    branches: 71,
  },
};

export const METRICS = ["lines", "functions", "statements", "branches"];
const NON_EMPTY_PER_FILE_METRICS = new Set(["lines", "statements"]);

function normalizePath(p) {
  return String(p).replace(/\\/g, "/");
}

function truncatePct(covered, total) {
  if (total === 0) return 0;
  return Math.floor((covered / total) * 10000) / 100;
}

function meetsThreshold(covered, total, threshold) {
  return covered * 100 >= threshold * total;
}

function findEntryForRelPath(summary, relPath) {
  const target = normalizePath(relPath);
  const targetLower = target.toLowerCase();
  const suffix = `/${target}`;
  const suffixLower = suffix.toLowerCase();

  const matches = [];
  for (const [key, value] of Object.entries(summary)) {
    if (key === "total") continue;
    const norm = normalizePath(key);
    const normLower = norm.toLowerCase();
    if (
      norm === target ||
      norm.endsWith(suffix) ||
      normLower === targetLower ||
      normLower.endsWith(suffixLower)
    ) {
      matches.push({ key, value });
    }
  }
  if (matches.length === 0) {
    return { error: `missing coverage entry for ${relPath}` };
  }
  if (matches.length > 1) {
    return {
      error: `ambiguous coverage entries for ${relPath}: ${matches.map((m) => m.key).join(", ")}`,
    };
  }
  return { entry: matches[0].value, matchedKey: matches[0].key };
}

function validateMetricBucket(entry, fileLabel, metric) {
  const bucket = entry?.[metric];
  if (
    !bucket ||
    typeof bucket.total !== "number" ||
    typeof bucket.covered !== "number" ||
    !Number.isFinite(bucket.total) ||
    !Number.isFinite(bucket.covered) ||
    bucket.total < 0 ||
    bucket.covered < 0 ||
    bucket.covered > bucket.total
  ) {
    return { error: `invalid ${metric} bucket for ${fileLabel}` };
  }
  const pct = truncatePct(bucket.covered, bucket.total);
  return { total: bucket.total, covered: bucket.covered, pct };
}

export function evaluateUiGuardCoverage(summary, options = {}) {
  const files = options.files ?? UI_GUARD_FILES;
  const aggregateThresholds = options.aggregateThresholds ?? AGGREGATE_THRESHOLDS;
  const perFileFloors = options.perFileFloors ?? PER_FILE_FLOORS;

  if (!summary || typeof summary !== "object" || Array.isArray(summary)) {
    return {
      ok: false,
      errors: ["coverage summary must be a JSON object"],
      aggregate: null,
      perFile: {},
    };
  }

  if (!Array.isArray(files) || files.length === 0) {
    return {
      ok: false,
      errors: ["ui-guard files list must be a non-empty array"],
      aggregate: null,
      perFile: {},
    };
  }

  const normalizedUnique = new Set(files.map((f) => normalizePath(f).toLowerCase()));
  if (normalizedUnique.size !== files.length) {
    return {
      ok: false,
      errors: ["ui-guard files list contains duplicate paths"],
      aggregate: null,
      perFile: {},
    };
  }

  const errors = [];
  const perFile = {};
  const totals = {
    lines: { covered: 0, total: 0 },
    functions: { covered: 0, total: 0 },
    statements: { covered: 0, total: 0 },
    branches: { covered: 0, total: 0 },
  };

  for (const relPath of files) {
    const found = findEntryForRelPath(summary, relPath);
    if (found.error) {
      errors.push(found.error);
      continue;
    }

    const fileMetrics = {};
    let fileValid = true;
    for (const metric of METRICS) {
      const checked = validateMetricBucket(found.entry, relPath, metric);
      if (checked.error) {
        errors.push(checked.error);
        fileValid = false;
        continue;
      }
      totals[metric].covered += checked.covered;
      totals[metric].total += checked.total;
      fileMetrics[metric] = checked;
    }

    if (fileValid) {
      perFile[relPath] = fileMetrics;
      const floor = perFileFloors[relPath];
      if (floor) {
        for (const metric of METRICS) {
          const m = fileMetrics[metric];
          if (m.total === 0 && NON_EMPTY_PER_FILE_METRICS.has(metric)) {
            errors.push(
              `[per-file floor] ${relPath} ${metric}: total is 0 (fail-closed: instrumentation missing or empty file)`,
            );
            continue;
          }
          if (
            typeof floor[metric] === "number" &&
            m.total > 0 &&
            !meetsThreshold(m.covered, m.total, floor[metric])
          ) {
            errors.push(
              `[per-file floor] ${relPath} ${metric}: ${m.pct.toFixed(2)}% (${m.covered}/${m.total}) < ${floor[metric]}%`,
            );
          }
        }
      }
    }
  }

  const allFilesValid = Object.keys(perFile).length === files.length;
  const aggregate = {};
  for (const metric of METRICS) {
    const { covered, total } = totals[metric];
    const pct = truncatePct(covered, total);
    aggregate[metric] = { covered, total, pct };
    if (allFilesValid) {
      if (total === 0) {
        errors.push(
          `[ui-guard aggregate] ${metric}: total is 0 across ${files.length} files (fail-closed)`,
        );
      } else if (!meetsThreshold(covered, total, aggregateThresholds[metric])) {
        errors.push(
          `[ui-guard aggregate] ${metric}: ${pct.toFixed(2)}% (${covered}/${total}) < ${aggregateThresholds[metric]}%`,
        );
      }
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    aggregate,
    perFile,
  };
}

function parseArgs(argv) {
  let summaryPath = "coverage/vitest/coverage-summary.json";
  let json = false;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--summary") {
      if (i + 1 >= argv.length) {
        throw new Error("--summary requires a file path");
      }
      summaryPath = argv[i + 1];
      i += 1;
    } else if (arg === "--json") {
      json = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/check-ui-guard-coverage.mjs [--summary <path>] [--json]",
      );
      process.exit(0);
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }
  return { summaryPath, json };
}

function main() {
  let args;
  try {
    args = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`[ui-guard-coverage] ERROR: ${err.message}`);
    process.exit(1);
  }

  const resolvedPath = path.resolve(process.cwd(), args.summaryPath);
  if (!fs.existsSync(resolvedPath)) {
    console.error(
      `[ui-guard-coverage] FAIL: coverage summary not found at ${resolvedPath} (run npm run test:coverage first)`,
    );
    process.exit(1);
  }

  let parsed;
  try {
    parsed = JSON.parse(fs.readFileSync(resolvedPath, "utf8"));
  } catch (err) {
    console.error(`[ui-guard-coverage] FAIL: invalid JSON at ${resolvedPath}: ${err.message}`);
    process.exit(1);
  }

  const result = evaluateUiGuardCoverage(parsed);

  if (args.json) {
    console.log(JSON.stringify(result, null, 2));
  } else {
    const agg = result.aggregate;
    const summaryLine = agg
      ? METRICS.map(
          (m) => `${m}=${agg[m].pct.toFixed(2)}% (floor ${AGGREGATE_THRESHOLDS[m]}%)`,
        ).join(", ")
      : "unavailable";
    if (result.ok) {
      console.log(`[ui-guard-coverage] PASS (${UI_GUARD_FILES.length} files): ${summaryLine}`);
    } else {
      console.error(`[ui-guard-coverage] FAIL: ${summaryLine}`);
      for (const err of result.errors) {
        console.error(`  - ${err}`);
      }
    }
  }

  process.exit(result.ok ? 0 : 1);
}

const isMain =
  process.argv[1] &&
  path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (isMain) {
  main();
}

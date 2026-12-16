#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  AGGREGATE_THRESHOLDS,
  PER_FILE_FLOORS,
  UI_GUARD_FILES,
  evaluateUiGuardCoverage,
} from "./check-ui-guard-coverage.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const SCRIPT_PATH = path.join(__dirname, "check-ui-guard-coverage.mjs");

function makeBucket(covered, total) {
  const pct = total === 0 ? 0 : Math.floor((covered / total) * 10000) / 100;
  return { total, covered, skipped: 0, pct };
}

function makePassingSummary(prefix = "/repo/") {
  const join = (rel) => `${prefix}${rel}`;
  return {
    total: {},
    [join("src/App.vue")]: {
      lines: makeBucket(93, 100),
      functions: makeBucket(97, 100),
      statements: makeBucket(93, 100),
      branches: makeBucket(83, 100),
    },
    [join("src/components/HomeWorkspace.vue")]: {
      lines: makeBucket(84, 100),
      functions: makeBucket(87, 100),
      statements: makeBucket(83, 100),
      branches: makeBucket(76, 100),
    },
    [join("src/components/home-workspace/useWorkspaceTurnEvents.ts")]: {
      lines: makeBucket(83, 100),
      functions: makeBucket(88, 100),
      statements: makeBucket(82, 100),
      branches: makeBucket(75, 100),
    },
    [join("src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts")]: {
      lines: makeBucket(75, 100),
      functions: makeBucket(92, 100),
      statements: makeBucket(75, 100),
      branches: makeBucket(72, 100),
    },
    [join("src/components/HomeSessionSidebar.vue")]: {
      lines: makeBucket(87, 100),
      functions: makeBucket(83, 100),
      statements: makeBucket(83, 100),
      branches: makeBucket(76, 100),
    },
    [join("src/stores/runtime.ts")]: {
      lines: makeBucket(80, 100),
      functions: makeBucket(80, 100),
      statements: makeBucket(80, 100),
      branches: makeBucket(75, 100),
    },
  };
}

let passed = 0;
function test(name, fn) {
  fn();
  passed += 1;
  console.log(`  [PASS] ${name}`);
}

console.log("Running check-ui-guard-coverage.spec.mjs...");

test("1. passing Linux summary meets both aggregate and per-file floors", () => {
  const summary = makePassingSummary("/home/runner/work/pony-agent/pony-agent/");
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, true, `expected pass, got errors: ${res.errors.join("; ")}`);
  assert.equal(Object.keys(res.perFile).length, UI_GUARD_FILES.length);
});

test("2. passing Windows backslash & case-insensitive drive/path are normalized and matched", () => {
  const raw = makePassingSummary("c:\\a\\pony-agent\\pony-agent\\");
  const winSummary = { total: {} };
  for (const [k, v] of Object.entries(raw)) {
    if (k === "total") continue;
    winSummary[k.replace(/\//g, "\\").toLowerCase()] = v;
  }
  const res = evaluateUiGuardCoverage(winSummary);
  assert.equal(res.ok, true, `expected pass on win32 lowercase paths, got: ${res.errors.join("; ")}`);
});

test("3. fails closed when one of the 6 UI-guard files is missing", () => {
  const summary = makePassingSummary("/repo/");
  delete summary["/repo/src/components/home-workspace/useWorkspaceTurnEvents.ts"];
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(
    res.errors.some((e) => e.includes("missing coverage entry") && e.includes("useWorkspaceTurnEvents.ts")),
  );
});

test("4. fails closed on ambiguous duplicate coverage entries", () => {
  const summary = makePassingSummary("/repo/");
  summary["/other-repo/src/App.vue"] = summary["/repo/src/App.vue"];
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("ambiguous coverage entries") && e.includes("src/App.vue")));
});

test("5. fails when aggregate drops below re-anchored floor even if composables pass", () => {
  const summary = makePassingSummary("/repo/");
  summary["/repo/src/App.vue"].lines = makeBucket(50, 100);
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(
    res.errors.some((e) => e.includes("[ui-guard aggregate]") && e.includes("lines")),
    `expected aggregate lines failure, got: ${res.errors.join("; ")}`,
  );
});

test("6. exact fractional comparison prevents rounding-up loophole (82.996% < 83%)", () => {
  const summary = makePassingSummary("/repo/");
  // Make total lines = 100000 and covered = 82996 across the 6 files while composables meet their floors
  summary["/repo/src/App.vue"].lines = makeBucket(82596, 99500);
  summary["/repo/src/components/HomeWorkspace.vue"].lines = makeBucket(84, 100);
  summary["/repo/src/components/home-workspace/useWorkspaceTurnEvents.ts"].lines = makeBucket(83, 100);
  summary["/repo/src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts"].lines = makeBucket(75, 100);
  summary["/repo/src/components/HomeSessionSidebar.vue"].lines = makeBucket(83, 100);
  summary["/repo/src/stores/runtime.ts"].lines = makeBucket(75, 100);
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(
    res.errors.some((e) => e.includes("[ui-guard aggregate]") && e.includes("lines")),
    `expected 82.996% to fail 83% floor, got: ${res.errors.join("; ")}`,
  );
});

test("7. fails when a composable drops below its per-file floor even if aggregate passes", () => {
  const summary = makePassingSummary("/repo/");
  summary["/repo/src/App.vue"] = {
    lines: makeBucket(990, 1000),
    functions: makeBucket(990, 1000),
    statements: makeBucket(990, 1000),
    branches: makeBucket(990, 1000),
  };
  summary["/repo/src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts"].lines =
    makeBucket(70, 100);
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(
    res.errors.some(
      (e) =>
        e.includes("[per-file floor]") &&
        e.includes("useWorkspaceCommandsAndShortcuts.ts") &&
        e.includes("lines"),
    ),
  );
});

test("8. fails closed when total===0 for aggregate or guarded composable lines/statements", () => {
  const summary = makePassingSummary("/repo/");
  summary["/repo/src/components/home-workspace/useWorkspaceTurnEvents.ts"].lines = makeBucket(0, 0);
  const resPerFile = evaluateUiGuardCoverage(summary);
  assert.equal(resPerFile.ok, false);
  assert.ok(resPerFile.errors.some((e) => e.includes("total is 0") && e.includes("useWorkspaceTurnEvents.ts")));

  const zeroAgg = makePassingSummary("/repo/");
  for (const k of Object.keys(zeroAgg)) {
    if (k === "total") continue;
    zeroAgg[k].branches = makeBucket(0, 0);
  }
  const resAgg = evaluateUiGuardCoverage(zeroAgg);
  assert.equal(resAgg.ok, false);
  assert.ok(resAgg.errors.some((e) => e.includes("[ui-guard aggregate]") && e.includes("total is 0")));
});

test("9. fails closed on malformed summary, empty/duplicate files list, or invalid bucket", () => {
  assert.equal(evaluateUiGuardCoverage(null).ok, false);
  assert.equal(evaluateUiGuardCoverage([]).ok, false);
  assert.equal(evaluateUiGuardCoverage(makePassingSummary("/repo/"), { files: [] }).ok, false);
  assert.equal(
    evaluateUiGuardCoverage(makePassingSummary("/repo/"), {
      files: ["src/App.vue", "src/App.vue"],
    }).ok,
    false,
  );

  const summary = makePassingSummary("/repo/");
  summary["/repo/src/App.vue"].branches = { total: 10, covered: 12 };
  const res = evaluateUiGuardCoverage(summary);
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("invalid branches bucket")));
});

test("10. CLI handles missing file, null JSON, invalid args, and --json output cleanly", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ui-guard-spec-"));
  try {
    const runFail = (args) => {
      try {
        execFileSync(process.execPath, [SCRIPT_PATH, ...args], { encoding: "utf8", stdio: "pipe" });
        return { status: 0, stderr: "" };
      } catch (err) {
        return { status: err.status, stderr: String(err.stderr ?? "") };
      }
    };

    const missing = runFail(["--summary", path.join(tmpDir, "missing.json")]);
    assert.equal(missing.status, 1);

    const unknownArg = runFail(["--bogus"]);
    assert.equal(unknownArg.status, 1);

    const missingVal = runFail(["--summary"]);
    assert.equal(missingVal.status, 1);

    const nullJsonPath = path.join(tmpDir, "null.json");
    fs.writeFileSync(nullJsonPath, "null", "utf8");
    const nullRes = runFail(["--summary", nullJsonPath]);
    assert.equal(nullRes.status, 1);
    assert.ok(nullRes.stderr.includes("[ui-guard-coverage] FAIL"));
    assert.ok(!nullRes.stderr.includes("TypeError"));

    const validPath = path.join(tmpDir, "summary.json");
    fs.writeFileSync(validPath, JSON.stringify(makePassingSummary("/repo/")), "utf8");
    const jsonOut = execFileSync(process.execPath, [SCRIPT_PATH, "--summary", validPath, "--json"], {
      encoding: "utf8",
    });
    const parsedOut = JSON.parse(jsonOut);
    assert.equal(parsedOut.ok, true);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("11. exported threshold constants match ADR v4 re-anchored floors", () => {
  assert.deepEqual(AGGREGATE_THRESHOLDS, { lines: 83, functions: 86, statements: 81, branches: 75 });
  assert.deepEqual(PER_FILE_FLOORS["src/components/home-workspace/useWorkspaceTurnEvents.ts"], {
    lines: 82,
    functions: 87,
    statements: 81,
    branches: 75,
  });
  assert.deepEqual(
    PER_FILE_FLOORS["src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts"],
    {
      lines: 75,
      functions: 92,
      statements: 75,
      branches: 71,
    },
  );
});

console.log(`All ${passed} check-ui-guard-coverage tests passed.`);

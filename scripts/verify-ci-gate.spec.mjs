#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { evaluateVerifyGate } from "./verify-ci-gate.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const SCRIPT_PATH = path.join(__dirname, "verify-ci-gate.mjs");

let passed = 0;
function test(name, fn) {
  fn();
  passed += 1;
  console.log(`  [PASS] ${name}`);
}

const BASE_DOCS_ONLY = {
  changesResult: "success",
  needsRust: "false",
  needsFrontend: "false",
  needsTauri: "false",
  ciMacosEnabled: "",
  verifyFrontendResult: "skipped",
  verifyLinuxResult: "skipped",
  verifyWinResult: "skipped",
  verifyMacosResult: "skipped",
  releaseCheckResult: "success",
};

const BASE_FRONTEND_ONLY = {
  ...BASE_DOCS_ONLY,
  needsFrontend: "true",
  verifyFrontendResult: "success",
};

const BASE_FULL_RUST = {
  changesResult: "success",
  needsRust: "true",
  needsFrontend: "true",
  needsTauri: "true",
  ciMacosEnabled: "false",
  verifyFrontendResult: "success",
  verifyLinuxResult: "success",
  verifyWinResult: "success",
  verifyMacosResult: "skipped",
  releaseCheckResult: "success",
};

console.log("Running verify-ci-gate.spec.mjs...");

test("1. docs-only PR passes when only changes + release-check succeed", () => {
  const res = evaluateVerifyGate(BASE_DOCS_ONLY);
  assert.equal(res.ok, true, res.errors.join("; "));
});

test("2. frontend-only PR passes when verify-frontend + release-check succeed", () => {
  const res = evaluateVerifyGate(BASE_FRONTEND_ONLY);
  assert.equal(res.ok, true, res.errors.join("; "));
});

test("3. full Rust + frontend PR passes with macOS disabled and skipped", () => {
  const res = evaluateVerifyGate(BASE_FULL_RUST);
  assert.equal(res.ok, true, res.errors.join("; "));
});

test("4. pure Rust non-tauri PR allows verify-frontend skipped", () => {
  const res = evaluateVerifyGate({
    ...BASE_FULL_RUST,
    needsFrontend: "false",
    needsTauri: "false",
    verifyFrontendResult: "skipped",
  });
  assert.equal(res.ok, true, res.errors.join("; "));
});

test("5. needs_tauri=true requires verify-frontend even when needs_frontend=false", () => {
  const res = evaluateVerifyGate({
    ...BASE_FULL_RUST,
    needsFrontend: "false",
    needsTauri: "true",
    verifyFrontendResult: "skipped",
  });
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("[verify-frontend]")));
});

test("6. macOS enabled + needs_rust=true requires verify-macos=success", () => {
  const failRes = evaluateVerifyGate({
    ...BASE_FULL_RUST,
    ciMacosEnabled: "true",
    verifyMacosResult: "skipped",
  });
  assert.equal(failRes.ok, false);
  assert.ok(failRes.errors.some((e) => e.includes("[verify-macos]")));

  const passRes = evaluateVerifyGate({
    ...BASE_FULL_RUST,
    ciMacosEnabled: "true",
    verifyMacosResult: "success",
  });
  assert.equal(passRes.ok, true, passRes.errors.join("; "));
});

test("7. macOS enabled on docs-only PR still allows verify-macos=skipped", () => {
  const res = evaluateVerifyGate({
    ...BASE_DOCS_ONLY,
    ciMacosEnabled: "true",
  });
  assert.equal(res.ok, true, res.errors.join("; "));
});

test("8. illegal skipped on verify-linux or verify-win when needs_rust=true fails closed", () => {
  for (const field of ["verifyLinuxResult", "verifyWinResult"]) {
    const res = evaluateVerifyGate({
      ...BASE_FULL_RUST,
      [field]: "skipped",
    });
    assert.equal(res.ok, false, `expected fail when ${field}=skipped`);
  }
});

test("9. release-check skipped or failed always fails closed (even on docs-only)", () => {
  for (const state of ["skipped", "failure", "cancelled", ""]) {
    const res = evaluateVerifyGate({
      ...BASE_DOCS_ONLY,
      releaseCheckResult: state,
    });
    assert.equal(res.ok, false, `expected fail when release-check=${state}`);
  }
});

test("10. changes failure or empty/invalid scope flags fail closed", () => {
  assert.equal(evaluateVerifyGate({ ...BASE_DOCS_ONLY, changesResult: "failure" }).ok, false);
  assert.equal(evaluateVerifyGate({ ...BASE_DOCS_ONLY, needsRust: "" }).ok, false);
  assert.equal(evaluateVerifyGate({ ...BASE_DOCS_ONLY, needsFrontend: "yes" }).ok, false);
  assert.equal(evaluateVerifyGate({ ...BASE_DOCS_ONLY, needsTauri: "null" }).ok, false);
});

test("11. any upstream failure or cancelled fails closed even when job was optional", () => {
  for (const state of ["failure", "cancelled"]) {
    assert.equal(
      evaluateVerifyGate({ ...BASE_DOCS_ONLY, verifyWinResult: state }).ok,
      false,
      `expected fail on optional verify-win=${state}`,
    );
    assert.equal(
      evaluateVerifyGate({ ...BASE_FULL_RUST, verifyMacosResult: state }).ok,
      false,
      `expected fail on optional verify-macos=${state}`,
    );
  }
});

test("12. CLI reads env vars and returns exit 0 / exit 1 accurately", () => {
  const passEnv = {
    ...process.env,
    CHANGES_RESULT: "success",
    NEEDS_RUST: "false",
    NEEDS_FRONTEND: "true",
    NEEDS_TAURI: "false",
    CI_MACOS_ENABLED: "",
    VERIFY_FRONTEND_RESULT: "success",
    VERIFY_LINUX_RESULT: "skipped",
    VERIFY_WIN_RESULT: "skipped",
    VERIFY_MACOS_RESULT: "skipped",
    RELEASE_CHECK_RESULT: "success",
  };
  const out = execFileSync(process.execPath, [SCRIPT_PATH], {
    env: passEnv,
    encoding: "utf8",
  });
  assert.ok(out.includes("[verify-ci-gate] PASS"));

  let exitCode = 0;
  try {
    execFileSync(process.execPath, [SCRIPT_PATH], {
      env: { ...passEnv, VERIFY_FRONTEND_RESULT: "skipped" },
      stdio: "pipe",
    });
  } catch (err) {
    exitCode = err.status;
  }
  assert.equal(exitCode, 1, "expected CLI exit 1 on illegal skipped verify-frontend");
});


test("13. CI_MACOS_ENABLED='True' (case-insensitive) requires verify-macos=success", () => {
  const res = evaluateVerifyGate({
    ...BASE_FULL_RUST,
    ciMacosEnabled: "True",
    verifyMacosResult: "skipped",
  });
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("[verify-macos]")));
});

test("14. inconsistent flags needs_tauri=true && needs_rust=false fails closed", () => {
  const res = evaluateVerifyGate({
    ...BASE_DOCS_ONLY,
    needsTauri: "true",
    needsRust: "false",
    verifyFrontendResult: "success",
  });
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("inconsistent flags")));
});

console.log(`All ${passed} verify-ci-gate tests passed.`);

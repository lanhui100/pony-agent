#!/usr/bin/env node
// CI 聚合门禁 `verify` 的 fail-closed 真值矩阵校验器。
//
// 设计依据（ADR 2026-12-16-ci-pipeline-time-economics-and-windows-split §3）：
//   - `verify` 是 main 分支 Ruleset 必过项（与 `governance`、`release-check` 并列）。
//   - 上游 job 按 `changes` 产出的 flags 条件执行；本脚本在 `verify` job 中依据真值矩阵
//     验证每个上游 job 的最终状态，杜绝「上游异常跳过却把聚合门禁判绿」的 fail-open 漏洞。
//   - 任何非法/缺失 flag、非法跨 flag 组合、任何 failure/cancelled/未知状态、或必跑 job 被 skipped，一律 exit 1。

import path from "node:path";
import { fileURLToPath } from "node:url";

const VALID_BOOLS = new Set(["true", "false"]);
const ALLOWED_RESULTS = new Set(["success", "skipped"]);

function checkJobResult(name, result, required, errors) {
  if (!result || typeof result !== "string") {
    errors.push(`[${name}] missing or empty job result`);
    return;
  }
  if (!ALLOWED_RESULTS.has(result)) {
    errors.push(`[${name}] disallowed job result '${result}' (must be success${required ? "" : " or skipped"})`);
    return;
  }
  if (required && result !== "success") {
    errors.push(`[${name}] was '${result}' but is required to be 'success' under current scope flags`);
  }
}

export function evaluateVerifyGate(input) {
  const errors = [];

  const changesResult = input.changesResult ?? "";
  const needsRust = input.needsRust ?? "";
  const needsFrontend = input.needsFrontend ?? "";
  const needsTauri = input.needsTauri ?? "";
  const ciMacosEnabled = String(input.ciMacosEnabled ?? "").trim().toLowerCase();

  const verifyFrontendResult = input.verifyFrontendResult ?? "";
  const verifyLinuxResult = input.verifyLinuxResult ?? "";
  const verifyWinResult = input.verifyWinResult ?? "";
  const verifyMacosResult = input.verifyMacosResult ?? "";
  const releaseCheckResult = input.releaseCheckResult ?? "";

  // 1. changes job 必须先 success，否则其 outputs 不可信
  checkJobResult("changes", changesResult, true, errors);

  // 2. 关键 scope flag 必须是严格的 "true" | "false"，空值或其它值一律 fail-closed
  for (const [flagName, flagValue] of [
    ["needs_rust", needsRust],
    ["needs_frontend", needsFrontend],
    ["needs_tauri", needsTauri],
  ]) {
    if (!VALID_BOOLS.has(flagValue)) {
      errors.push(`[scope] invalid or empty flag ${flagName}='${flagValue}' (expected 'true' or 'false')`);
    }
  }

  // 2b. 跨 flag 不变量：needs_tauri=true 必然要求 needs_rust=true
  if (needsTauri === "true" && needsRust !== "true") {
    errors.push(`[scope] inconsistent flags: needs_tauri='true' requires needs_rust='true' (got '${needsRust}')`);
  }

  // 即使 flag 非法，也继续检查所有上游 job 是否有 failure/cancelled，方便排障
  const rustRequired = needsRust === "true";
  const frontendRequired = needsFrontend === "true" || needsTauri === "true";
  // 与 GitHub Actions 表达式 `vars.CI_MACOS_ENABLED == 'true'`（大小写不敏感）对齐
  const macosRequired = ciMacosEnabled === "true" && rustRequired;

  // 3. release-check 为 Ruleset 必过项且禁止 job 级 if，始终必须 success
  checkJobResult("release-check", releaseCheckResult, true, errors);

  // 4. 按真值矩阵校验各平台/领域 job
  checkJobResult("verify-frontend", verifyFrontendResult, frontendRequired, errors);
  checkJobResult("verify-linux", verifyLinuxResult, rustRequired, errors);
  checkJobResult("verify-win", verifyWinResult, rustRequired, errors);
  checkJobResult("verify-macos", verifyMacosResult, macosRequired, errors);

  return {
    ok: errors.length === 0,
    errors,
    evaluated: {
      rustRequired,
      frontendRequired,
      macosRequired,
    },
  };
}

function readInputFromEnv(env) {
  return {
    changesResult: env.CHANGES_RESULT ?? "",
    needsRust: env.NEEDS_RUST ?? "",
    needsFrontend: env.NEEDS_FRONTEND ?? "",
    needsTauri: env.NEEDS_TAURI ?? "",
    ciMacosEnabled: env.CI_MACOS_ENABLED ?? "",
    verifyFrontendResult: env.VERIFY_FRONTEND_RESULT ?? "",
    verifyLinuxResult: env.VERIFY_LINUX_RESULT ?? "",
    verifyWinResult: env.VERIFY_WIN_RESULT ?? "",
    verifyMacosResult: env.VERIFY_MACOS_RESULT ?? "",
    releaseCheckResult: env.RELEASE_CHECK_RESULT ?? "",
  };
}

function main() {
  const input = readInputFromEnv(process.env);
  const res = evaluateVerifyGate(input);

  const summary = [
    `changes=${input.changesResult || "<empty>"}`,
    `needs_rust=${input.needsRust || "<empty>"}`,
    `needs_frontend=${input.needsFrontend || "<empty>"}`,
    `needs_tauri=${input.needsTauri || "<empty>"}`,
    `ci_macos_enabled=${input.ciMacosEnabled || "false"}`,
    `verify-frontend=${input.verifyFrontendResult || "<empty>"}`,
    `verify-linux=${input.verifyLinuxResult || "<empty>"}`,
    `verify-win=${input.verifyWinResult || "<empty>"}`,
    `verify-macos=${input.verifyMacosResult || "<empty>"}`,
    `release-check=${input.releaseCheckResult || "<empty>"}`,
  ].join(" ");

  if (res.ok) {
    console.log(`[verify-ci-gate] PASS: ${summary}`);
    process.exit(0);
  }

  console.error(`[verify-ci-gate] FAIL: ${summary}`);
  for (const err of res.errors) {
    console.error(`  - ${err}`);
  }
  process.exit(1);
}

const isMain =
  process.argv[1] &&
  path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (isMain) {
  main();
}

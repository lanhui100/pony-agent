#!/usr/bin/env node
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { checkEnvRegistry } from "./check-env-registry.mjs";

function mkTempRepo(regVars, codeFiles) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pony-env-spec-"));
  const regDir = path.join(dir, "docs/contracts");
  fs.mkdirSync(regDir, { recursive: true });
  fs.writeFileSync(
    path.join(regDir, "env-vars.json"),
    JSON.stringify({ version: 1, variables: regVars }, null, 2),
  );
  for (const [rel, body] of Object.entries(codeFiles)) {
    const full = path.join(dir, rel);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    fs.writeFileSync(full, body);
  }
  return dir;
}

// P1: 全部已登记放行
{
  const dir = mkTempRepo(
    { PONY_AGENT_HOME: { domain: "core" } },
    { "crates/a/src/lib.rs": 'let _ = std::env::var("PONY_AGENT_HOME");\n' },
  );
  const r = checkEnvRegistry(dir);
  assert.equal(r.ok, true);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N1: 出现未登记的 PONY_* 必拒
{
  const dir = mkTempRepo(
    { PONY_AGENT_HOME: { domain: "core" } },
    { "scripts/demo.mjs": 'const x = process.env.PONY_UNREGISTERED_SECRET_FLAG;\n' },
  );
  const r = checkEnvRegistry(dir);
  assert.equal(r.ok, false);
  assert.equal(r.unregistered[0].name, "PONY_UNREGISTERED_SECRET_FLAG");
  fs.rmSync(dir, { recursive: true, force: true });
}

// N2: 缺少清单文件 fail-closed
{
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pony-env-missing-"));
  const r = checkEnvRegistry(dir);
  assert.equal(r.ok, false);
  assert.match(r.error, /缺少环境变量清单/);
  fs.rmSync(dir, { recursive: true, force: true });
}

console.log("[env-registry.spec] PASS（P1 放行 + N1–N2 负样本全部符合预期）");

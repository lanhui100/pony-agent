#!/usr/bin/env node
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { checkCrateLayering } from "./check-crate-layering.mjs";

function mkTempRepo(members, crateTomls) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pony-layering-spec-"));
  const membersStr = members.map((m) => `    "${m}",`).join("\n");
  fs.writeFileSync(path.join(dir, "Cargo.toml"), `[workspace]\nmembers = [\n${membersStr}\n]\n`);
  for (const [rel, body] of Object.entries(crateTomls)) {
    const p = path.join(dir, rel);
    fs.mkdirSync(p, { recursive: true });
    fs.writeFileSync(path.join(p, "Cargo.toml"), body);
  }
  return dir;
}

// P1: 合规 L0/L2 放行
{
  const dir = mkTempRepo(["crates/pony-protocol", "crates/pony-provider"], {
    "crates/pony-protocol": '[package]\nname = "pony-protocol"\n[dependencies]\ntokio = { version = "1", features = ["sync"] }\n',
    "crates/pony-provider": '[package]\nname = "pony-provider"\n[dependencies]\nreqwest = "0.12"\n',
  });
  const r = checkCrateLayering(dir);
  assert.equal(r.ok, true, `P1 should pass: ${r.violations.join("; ")}`);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N1: L0 引入 tokio rt-multi-thread 必拒
{
  const dir = mkTempRepo(["crates/pony-protocol"], {
    "crates/pony-protocol": '[package]\nname = "pony-protocol"\n[dependencies]\ntokio = { version = "1", features = ["rt-multi-thread"] }\n',
  });
  const r = checkCrateLayering(dir);
  assert.equal(r.ok, false, "N1 should fail on L0 tokio rt-multi-thread");
  assert.match(r.violations[0], /rt-multi-thread/);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N2: L2 pony-provider 引入 rusqlite 必拒（无豁免）
{
  const dir = mkTempRepo(["crates/pony-provider"], {
    "crates/pony-provider": '[package]\nname = "pony-provider"\n[dependencies]\nrusqlite = "0.31"\n',
  });
  const r = checkCrateLayering(dir);
  assert.equal(r.ok, false, "N2 should fail on pony-provider rusqlite");
  assert.match(r.violations[0], /rusqlite/);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N3: 未登记的新 workspace crate 必拒（fail-closed）
{
  const dir = mkTempRepo(["crates/pony-mystery"], {
    "crates/pony-mystery": '[package]\nname = "pony-mystery"\n[dependencies]\n',
  });
  const r = checkCrateLayering(dir);
  assert.equal(r.ok, false, "N3 should fail on unregistered crate");
  assert.match(r.violations[0], /未登记/);
  fs.rmSync(dir, { recursive: true, force: true });
}

console.log("[crate-layering.spec] PASS（P1 放行 + N1–N3 负样本全部符合预期）");

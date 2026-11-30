#!/usr/bin/env node
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { checkFrontendLayering } from "./check-frontend-layering.mjs";

function mkTempFe(files) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pony-fe-layer-"));
  for (const [rel, body] of Object.entries(files)) {
    const full = path.join(dir, rel);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    fs.writeFileSync(full, body);
  }
  return dir;
}

// P1: 合规结构放行
{
  const dir = mkTempFe({
    "src/lib/helper.ts": 'import { safeInvoke } from "@/lib/tauri";\nexport const x = safeInvoke;\n',
    "src/components/Good.vue": '<script setup lang="ts">\nimport { useRuntimeStore } from "@/stores/runtime";\n</script>\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, true);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N1: src/lib/ 导入 @/stores 必拒
{
  const dir = mkTempFe({
    "src/lib/bad.ts": 'import { useRuntimeStore } from "@/stores/runtime";\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.match(r.violations[0], /src\/lib\/ 禁止导入 @\/stores/);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N2: 新增 .agents/ 导入必拒
{
  const dir = mkTempFe({
    "src/styles.css": '@import "../.agents/skills/demo/tokens.css";\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.match(r.violations[0], /\.agents\//);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N3: 新增组件直调 safeInvoke 必拒
{
  const dir = mkTempFe({
    "src/components/NewBad.vue": '<script setup lang="ts">\nimport { safeInvoke } from "@/lib/tauri";\n</script>\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.match(r.violations[0], /safeInvoke/);
  fs.rmSync(dir, { recursive: true, force: true });
}


// N4: 多行 import 绕过必拒
{
  const dir = mkTempFe({
    "src/components/MultiLine.vue": '<script setup lang="ts">\nimport {\n  safeInvoke\n} from "@/lib/tauri";\n</script>\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.match(r.violations[0], /safeInvoke/);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N5: 相对路径导入 stores / tauri 必拒
{
  const dir = mkTempFe({
    "src/lib/rel.ts": 'import { useRuntimeStore } from "../stores/runtime";\n',
    "src/components/sub/RelIpc.ts": 'import { safeListen } from "../../lib/tauri";\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.equal(r.violations.length, 2);
  fs.rmSync(dir, { recursive: true, force: true });
}

// N6: 命名空间导入与动态 import() 必拒
{
  const dir = mkTempFe({
    "src/components/Ns.ts": 'import * as tauri from "@/lib/tauri";\nexport const x = tauri;\n',
    "src/lib/dyn.ts": 'export const load = () => import("@/stores/runtime");\n',
  });
  const r = checkFrontendLayering(dir);
  assert.equal(r.ok, false);
  assert.equal(r.violations.length, 2);
  fs.rmSync(dir, { recursive: true, force: true });
}

console.log("[frontend-layering.spec] PASS（P1 放行 + N1–N6 负样本全部符合预期）");

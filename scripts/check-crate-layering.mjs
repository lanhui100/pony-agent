#!/usr/bin/env node
/**
 * check-crate-layering.mjs —— Workspace 分层依赖白名单门禁
 *
 * 契约真源：.agents/notes/proposed/architecture/2026-11-29-crate-layering-enforcement-and-host-io-convergence.md
 * 职责：
 *   1. 解析根 Cargo.toml 的 [workspace].members，要求每个成员都在 LAYER_REGISTRY 登记（防新 crate 脱管）。
 *   2. 静态检查各 crate Cargo.toml 的 [dependencies] 禁止引入的跨层依赖；存量已知违规必须显式登记在
 *      TEMPORARY_EXEMPTIONS（附 backlog 工单号），任何新增违规立即 exit 1（fail-closed）。
 *
 * 用法：
 *   node scripts/check-crate-layering.mjs [--root <repoRoot>]
 */
import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const LAYER_REGISTRY = {
  "crates/pony-protocol": {
    layer: "L0",
    forbidDeps: ["reqwest", "rusqlite"],
    forbidTokioFeatures: ["rt", "rt-multi-thread", "full"],
  },
  "crates/pony-observability": {
    layer: "L1",
    forbidDeps: ["rusqlite"],
  },
  "crates/pony-provider": {
    layer: "L2",
    forbidDeps: ["rusqlite", "tauri"],
  },
  "crates/pony-storage": {
    layer: "L2",
    forbidDeps: ["reqwest", "tauri"],
  },
  "crates/pony-tools": {
    layer: "L3",
    forbidDeps: ["rusqlite", "tauri"],
  },
  "crates/pony-acp": {
    layer: "L3",
    forbidDeps: ["rusqlite", "tauri"],
  },
  "crates/pony-agent-core": {
    layer: "L4",
    forbidDeps: ["tauri"],
  },
  "crates/pony-cli": {
    layer: "L5",
    forbidDeps: ["rusqlite", "tauri"],
  },
  "crates/pony-tui": {
    layer: "L5",
    forbidDeps: ["reqwest", "rusqlite", "tauri"],
  },
  "crates/pony-test-support": {
    layer: "TEST",
    forbidDeps: ["tauri"],
  },
  "src-tauri": {
    layer: "L5",
    forbidDeps: [],
  },
};

// 存量临时豁免（须绑定 backlog 工单号；波次 1/2 落地后逐项摘除）
const TEMPORARY_EXEMPTIONS = {
  "crates/pony-tools::rusqlite": "B1795916673521 (波次1：删除0源码引用死依赖)",
  "crates/pony-tui::reqwest": "B1795916673521 (波次1：更新检查收口至 pony-agent-core::agent::updater)",
  "crates/pony-cli::rusqlite": "B1795916673521 (波次1：只读查询收口至 pony-storage)",
  "crates/pony-observability::rusqlite": "B1795916673521 (波次2：usage_ledger/frontend_diagnostics SQL迁入 pony-storage)",
};

function parseWorkspaceMembers(rootCargoToml) {
  const m = rootCargoToml.match(/\[workspace\][\s\S]*?members\s*=\s*\[([\s\S]*?)\]/);
  if (!m) return [];
  const members = [];
  for (const hit of m[1].matchAll(/"([^"]+)"/g)) {
    members.push(hit[1]);
  }
  return members;
}

function parseDirectDependencies(cargoToml) {
  const deps = new Map();
  let inDeps = false;
  for (const rawLine of cargoToml.split(/\r?\n/)) {
    const line = rawLine.replace(/#.*$/, "").trim();
    if (!line) continue;
    const sec = line.match(/^\[([^\]]+)\]$/);
    if (sec) {
      const name = sec[1].trim();
      inDeps =
        name === "dependencies" ||
        name.endsWith(".dependencies") && !name.includes("dev-dependencies") && !name.includes("build-dependencies");
      continue;
    }
    if (!inDeps) continue;
    const kv = line.match(/^([a-zA-Z0-9_-]+)\s*=\s*(.+)$/);
    if (kv) {
      deps.set(kv[1], kv[2]);
    }
  }
  return deps;
}

export function checkCrateLayering(repoRoot) {
  const rootCargoPath = path.join(repoRoot, "Cargo.toml");
  if (!fs.existsSync(rootCargoPath)) {
    return { ok: false, violations: [`缺少根 Cargo.toml: ${rootCargoPath}`], exemptionsUsed: [] };
  }
  const members = parseWorkspaceMembers(fs.readFileSync(rootCargoPath, "utf8"));
  if (members.length === 0) {
    return { ok: false, violations: ["无法从根 Cargo.toml 解析 [workspace].members"], exemptionsUsed: [] };
  }

  const violations = [];
  const exemptionsUsed = [];

  for (const member of members) {
    const rule = LAYER_REGISTRY[member];
    if (!rule) {
      violations.push(`未登记的 workspace 成员「${member}」：请先在 scripts/check-crate-layering.mjs 的 LAYER_REGISTRY 声明层级与依赖约束`);
      continue;
    }
    const crateTomlPath = path.join(repoRoot, member, "Cargo.toml");
    if (!fs.existsSync(crateTomlPath)) {
      violations.push(`成员缺少 Cargo.toml: ${member}/Cargo.toml`);
      continue;
    }
    const deps = parseDirectDependencies(fs.readFileSync(crateTomlPath, "utf8"));

    for (const forbidden of rule.forbidDeps || []) {
      if (deps.has(forbidden)) {
        const key = `${member}::${forbidden}`;
        if (TEMPORARY_EXEMPTIONS[key]) {
          exemptionsUsed.push(`${key} ← ${TEMPORARY_EXEMPTIONS[key]}`);
        } else {
          violations.push(`[${rule.layer}] ${member}/Cargo.toml 禁止依赖「${forbidden}」（跨层违规）`);
        }
      }
    }

    if (rule.forbidTokioFeatures && deps.has("tokio")) {
      const tokioVal = deps.get("tokio") || "";
      for (const feat of rule.forbidTokioFeatures) {
        if (new RegExp(`["']${feat}["']`).test(tokioVal)) {
          violations.push(`[${rule.layer}] ${member}/Cargo.toml 禁止 tokio 特性「${feat}」`);
        }
      }
    }
  }

  return { ok: violations.length === 0, violations, exemptionsUsed, memberCount: members.length };
}

function main() {
  const args = process.argv.slice(2);
  let repoRoot = process.cwd();
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--root" && args[i + 1]) {
      repoRoot = path.resolve(args[++i]);
    } else if (args[i] === "-h" || args[i] === "--help") {
      console.log("用法：node scripts/check-crate-layering.mjs [--root <dir>]");
      process.exit(0);
    } else {
      console.error(`[crate-layering] 未知参数：${args[i]}`);
      process.exit(2);
    }
  }

  const res = checkCrateLayering(repoRoot);
  if (!res.ok) {
    for (const v of res.violations) {
      console.error(`[crate-layering] FAIL ${v}`);
    }
    process.exit(1);
  }
  console.log(
    `[crate-layering] PASS（校验 ${res.memberCount} 个 workspace 成员，0 新增跨层违规，${res.exemptionsUsed.length} 条工单豁免）`,
  );
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main();
}

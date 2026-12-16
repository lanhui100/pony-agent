#!/usr/bin/env node
/**
 * scripts/pre-push-check.spec.mjs —— L2 pre-push 动态路由正负样本单测。
 */
import assert from "node:assert/strict";
import path from "node:path";
import {
  NON_BLOCKING_BUSY_EXIT,
  runPrePushCheck,
} from "./pre-push-check.mjs";

const ZERO = "0".repeat(40);
const LOCAL = "a".repeat(40);
const REMOTE = "b".repeat(40);
const BASE = "c".repeat(40);
const FAKE_ROOT = "/fake/repo";

const MOCK_CRATES = new Map([
  [path.join(FAKE_ROOT, "crates", "pony-protocol", "Cargo.toml"), "pony-protocol"],
  [path.join(FAKE_ROOT, "crates", "pony-storage", "Cargo.toml"), "pony-storage"],
  [path.join(FAKE_ROOT, "crates", "pony-tools", "Cargo.toml"), "pony-tools"],
  [path.join(FAKE_ROOT, "crates", "pony-tui", "Cargo.toml"), "pony-tui"],
  [path.join(FAKE_ROOT, "crates", "pony-cli", "Cargo.toml"), "pony-cli"],
  [path.join(FAKE_ROOT, "src-tauri", "Cargo.toml"), "pony-agent"],
]);

let passed = 0;
function test(name, fn) {
  try {
    fn();
    console.log(`PASS  ${name}`);
    passed += 1;
  } catch (err) {
    console.error(`FAIL  ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
  }
}

function makeHarness({
  exists = [],
  diffMap = {},
  mergeBase = BASE,
  mergeBaseError = false,
  diffError = false,
  cmdReturn = 0,
  env = {},
} = {}) {
  const calls = [];
  const logs = [];
  const warns = [];
  const existSet = new Set(exists.map((rel) => path.join(FAKE_ROOT, rel)));

  const gitExec = (args) => {
    if (args[0] === "merge-base") {
      if (mergeBaseError) throw new Error("fatal: Not a valid object name origin/main");
      return `${mergeBase}\n`;
    }
    if (args.includes("diff")) {
      if (diffError) throw new Error("fatal: bad revision");
      const key = `${args[args.length - 2]}..${args[args.length - 1]}`;
      return (diffMap[key] ?? []).join("\n");
    }
    throw new Error(`unexpected git args: ${args.join(" ")}`);
  };

  const runCommand = (cmd, args, opts) => {
    calls.push({ cmd, args, env: opts?.env ?? {} });
    if (typeof cmdReturn === "function") return cmdReturn(cmd, args, opts);
    return cmdReturn;
  };

  return {
    calls,
    logs,
    warns,
    run: (stdin) =>
      runPrePushCheck(stdin, {
        repoRoot: FAKE_ROOT,
        platform: "linux",
        env,
        existsSync: (p) => existSet.has(p),
        readPackageName: (tomlPath) => MOCK_CRATES.get(tomlPath) ?? null,
        gitExec,
        runCommand,
        log: (m) => logs.push(m),
        warn: (m) => warns.push(m),
      }),
  };
}

test("1. 空 stdin 直接放行", () => {
  const h = makeHarness();
  assert.equal(h.run(""), 0);
  assert.equal(h.calls.length, 0);
});

test("2. 纯删除分支直接放行（local_sha 全 0）", () => {
  const h = makeHarness({ exists: ["node_modules", "target-check"] });
  assert.equal(h.run(`(delete) ${ZERO} refs/heads/old ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 0);
});

test("3. 纯 Tag 推送直接放行（local_ref 与 remote_ref 均覆盖）", () => {
  const h = makeHarness({ exists: ["node_modules", "target-check"] });
  assert.equal(h.run(`refs/tags/v0.1.212 ${LOCAL} refs/tags/v0.1.212 ${ZERO}\n`), 0);
  assert.equal(h.run(`refs/heads/release ${LOCAL} refs/tags/v0.1.212 ${ZERO}\n`), 0);
  assert.equal(h.calls.length, 0);
});

test("4. 纯文档变更直接放行（不跑 typecheck 也不跑 cargo）", () => {
  const h = makeHarness({
    exists: ["node_modules", "target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["docs/guide.md", ".agents/notes/proposed/x.md"] },
  });
  assert.equal(h.run(`refs/heads/feat/doc ${LOCAL} refs/heads/feat/doc ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 0);
});

test("5. 纯前端变更仅跑 npm run typecheck（不跑 Rust）", () => {
  const h = makeHarness({
    exists: ["node_modules", "target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["src/App.vue", "src/components/HomeWorkspace.vue"] },
  });
  assert.equal(h.run(`refs/heads/feat/ui ${LOCAL} refs/heads/feat/ui ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.calls[0].args, ["run", "typecheck"]);
});

test("6. 1-4 个 Rust crate 精准路由到 invoke-rust-target.mjs -p <crates> --lib --bins 且带 NONBLOCKING=1", () => {
  const h = makeHarness({
    exists: ["node_modules", "target-check"],
    diffMap: {
      [`${BASE}..${LOCAL}`]: [
        "crates/pony-cli/src/main.rs",
        "crates/pony-tui/src/app.rs",
      ],
    },
  });
  assert.equal(h.run(`refs/heads/feat/rust ${LOCAL} refs/heads/feat/rust ${ZERO}\n`), 0);
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].env.PONY_BUILD_LANE_NONBLOCKING, "1");
  assert.deepEqual(h.calls[0].args.slice(1), [
    "check",
    "check",
    "-p",
    "pony-cli",
    "-p",
    "pony-tui",
    "--lib",
    "--bins",
  ]);
});

test("7. 超过 4 个 crate 降级执行 check:fast（pony-agent-core --lib）", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: {
      [`${REMOTE}..${LOCAL}`]: [
        "crates/pony-protocol/src/lib.rs",
        "crates/pony-storage/src/lib.rs",
        "crates/pony-tools/src/lib.rs",
        "crates/pony-tui/src/lib.rs",
        "crates/pony-cli/src/lib.rs",
      ],
    },
  });
  assert.equal(h.run(`refs/heads/feat/many ${LOCAL} refs/heads/feat/many ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);
  assert.equal(h.calls[0].env.PONY_BUILD_LANE_NONBLOCKING, "1");
});

test("8. 修改根 Cargo.toml 降级执行 check:fast", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: {
      [`${REMOTE}..${LOCAL}`]: ["Cargo.toml", "crates/pony-cli/src/main.rs"],
    },
  });
  assert.equal(h.run(`refs/heads/feat/toml ${LOCAL} refs/heads/feat/toml ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);
});

test("9. 混合前端 + 单个 Rust crate：先 typecheck，再精准检查单个 crate --lib --bins 不误降级", () => {
  const h = makeHarness({
    exists: ["node_modules", "target-check"],
    diffMap: {
      [`${REMOTE}..${LOCAL}`]: ["src/App.vue", "crates/pony-cli/src/main.rs"],
    },
  });
  assert.equal(h.run(`refs/heads/feat/mix ${LOCAL} refs/heads/feat/mix ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 2);
  assert.deepEqual(h.calls[0].args, ["run", "typecheck"]);
  assert.deepEqual(h.calls[1].args.slice(1), ["check", "check", "-p", "pony-cli", "--lib", "--bins"]);
});

test("10. fail-safe：新分支无 origin/main（merge-base 失败）显式告警并降级 check:fast，绝不静默当纯文档放行", () => {
  const h = makeHarness({
    exists: ["node_modules", "target-check"],
    mergeBaseError: true,
  });
  assert.equal(h.run(`refs/heads/feat/new ${LOCAL} refs/heads/feat/new ${ZERO}\n`), 0);
  assert.ok(h.warns.some((w) => w.includes("fail-safe")));
  assert.equal(h.calls.length, 2);
  assert.deepEqual(h.calls[0].args, ["run", "typecheck"]);
  assert.deepEqual(h.calls[1].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);
});

test("11. 冷 worktree（无 target-check）跳过 Rust 检查并放行", () => {
  const h = makeHarness({
    exists: [],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["crates/pony-cli/src/main.rs"] },
  });
  assert.equal(h.run(`refs/heads/feat/cold ${LOCAL} refs/heads/feat/cold ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 0);
  assert.ok(h.logs.some((l) => l.includes("冷 worktree")));
});

test("12. PONY_SKIP_PUSH_RUST_CHECK=1 显式跳过 Rust 检查", () => {
  const h = makeHarness({
    exists: ["target-check"],
    env: { PONY_SKIP_PUSH_RUST_CHECK: "1" },
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["crates/pony-cli/src/main.rs"] },
  });
  assert.equal(h.run(`refs/heads/feat/skip ${LOCAL} refs/heads/feat/skip ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 0);
});

test("13. 非阻塞锁忙/高负载（exit 75）打印告警并放行（不阻断 git push）", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["crates/pony-cli/src/main.rs"] },
    cmdReturn: NON_BLOCKING_BUSY_EXIT,
  });
  assert.equal(h.run(`refs/heads/feat/busy ${LOCAL} refs/heads/feat/busy ${REMOTE}\n`), 0);
  assert.ok(h.warns.some((w) => w.includes("exit 75")));
});

test("14. 真实编译错误（exit 101）必须阻断 git push", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["crates/pony-cli/src/main.rs"] },
    cmdReturn: 101,
  });
  assert.equal(h.run(`refs/heads/feat/err ${LOCAL} refs/heads/feat/err ${REMOTE}\n`), 101);
});

test("15. 混合推送（Tag + 代码分支 / 删除 + 代码分支）仍检查代码分支", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["src-tauri/src/main.rs"] },
  });
  const stdin = [
    `refs/tags/v0.1.213 ${LOCAL} refs/tags/v0.1.213 ${ZERO}`,
    `(delete) ${ZERO} refs/heads/stale ${REMOTE}`,
    `refs/heads/feat/tauri ${LOCAL} refs/heads/feat/tauri ${REMOTE}`,
  ].join("\n");
  assert.equal(h.run(stdin), 0);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent", "--lib", "--bins"]);
});

test("16. force-push diff 失败与 malformed stdin 均触发 fail-safe 降级", () => {
  const hDiff = makeHarness({ exists: ["target-check"], diffError: true });
  assert.equal(hDiff.run(`refs/heads/feat/fp ${LOCAL} refs/heads/feat/fp ${REMOTE}\n`), 0);
  assert.ok(hDiff.warns.some((w) => w.includes("fail-safe")));
  assert.deepEqual(hDiff.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);

  const hBad = makeHarness({ exists: ["target-check"] });
  assert.equal(hBad.run("malformed-only-two-cols abc123\n"), 0);
  assert.ok(hBad.warns.some((w) => w.includes("fail-safe")));
  assert.deepEqual(hBad.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);
});

test("17. crates/<非crate目录>（无 Cargo.toml）安全降级 check:fast，不传无效 -p", () => {
  const h = makeHarness({
    exists: ["target-check"],
    diffMap: { [`${REMOTE}..${LOCAL}`]: ["crates/misc/notes.md"] },
  });
  assert.equal(h.run(`refs/heads/feat/misc ${LOCAL} refs/heads/feat/misc ${REMOTE}\n`), 0);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(h.calls[0].args.slice(1), ["check", "check", "-p", "pony-agent-core", "--lib"]);
});

if (!process.exitCode) {
  console.log(`pre-push-check.spec: PASS (${passed}/${passed})`);
}

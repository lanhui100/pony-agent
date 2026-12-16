#!/usr/bin/env node
/**
 * scripts/check-windows-test-guard.spec.mjs —— Windows 门控测试机械守卫正负样本单测。
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  analyzeRustTestFile,
  isTestFileCoveredByWinCommands,
  parseTestFileIdentity,
  parseVerifyWinCommands,
  runWindowsTestGuard,
} from "./check-windows-test-guard.mjs";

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

test("1. 纯空 #[cfg(not(unix))] 跳过桩被静态识别并豁免", () => {
  const src = `
    fn helper(root: &Path, touched: bool) {
      #[cfg(unix)]
      { do_unix(root); }
      #[cfg(not(unix))]
      {
        // 非 unix 平台无法构造符号链接：显式跳过
        let _ = (&root, &touched);
      }
    }
  `;
  const res = analyzeRustTestFile(src);
  assert.equal(res.hits.length, 1);
  assert.equal(res.exemptOnly, true);
  assert.equal(res.requiresWindowsCoverage, false);
});

test("2. #[cfg(not(unix))] 内含函数调用、断言、索引或解引用绝不豁免", () => {
  assert.equal(analyzeRustTestFile("#[cfg(not(unix))] { let _ = run_win(); }").requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile("#[cfg(not(unix))] { assert!(true); }").requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile("#[cfg(not(unix))] { let _ = arr[0]; }").requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile("#[cfg(not(unix))] { let _ = *ptr; }").requiresWindowsCoverage, true);
});

test("3. 字符字面量 '\"' / b'\"' 不得破坏引号配对而吞掉后续 #[cfg(windows)]（P0-1 回归）", () => {
  const src = `
    fn helper<'a>(s: &'a str, b: u8) -> bool {
      s.contains('"') || b == b'"' || s.contains('\\'')
    }
    #[cfg(windows)]
    #[test]
    fn real_win_test() { assert!(true); }
  `;
  const res = analyzeRustTestFile(src);
  assert.equal(res.hits.length, 1);
  assert.equal(res.requiresWindowsCoverage, true);
});

test("4. target_family / cfg_attr 必检，not(windows) 与 cfg_attr(windows, ignore) 不误报（P1-4 回归）", () => {
  assert.equal(analyzeRustTestFile('#[cfg(target_family = "windows")] fn f() {}').requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile('#[cfg(not(target_family = "unix"))] fn f() {}').requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile("#[cfg_attr(windows, should_panic)] fn f() {}").requiresWindowsCoverage, true);
  assert.equal(analyzeRustTestFile("#[cfg(not(windows))] fn unix_only() {}").requiresWindowsCoverage, false);
  assert.equal(analyzeRustTestFile('#[cfg_attr(windows, ignore = "unix only")] fn f() {}').requiresWindowsCoverage, false);
  assert.equal(analyzeRustTestFile("#[cfg(all(not(unix), test))] fn f() {}").requiresWindowsCoverage, true);
});

test("5. 注释、普通/原始/C 原始字符串中提及 cfg(windows) 不误报", () => {
  const src = `
    //! 文档注释里提到 #[cfg(windows)] 与 cfg!(windows)
    /* 块注释 /* 嵌套 #[cfg(windows)] */ */
    fn demo() {
      let s = "#[cfg(windows)] fn fake() {}";
      let r = r#"if cfg!(windows) {}"#;
      let c = cr#"#[cfg(windows)]"#;
      let _ = (s, r, c);
    }
  `;
  const res = analyzeRustTestFile(src);
  assert.equal(res.hits.length, 0);
  assert.equal(res.requiresWindowsCoverage, false);
});

test("6. -E 否定/差集/交集/多 -E 表达式必须 fail-closed（P0-2 回归）", () => {
  const wf = `
jobs:
  verify-win:
    steps:
      - run: |
          node scripts/invoke-rust-target.mjs test nextest run -p demo-core --test runtime_suite -E 'not(test(foo::))'
          node scripts/invoke-rust-target.mjs test nextest run -p demo-core --test runtime_suite -E 'all() - test(bar::)'
          node scripts/invoke-rust-target.mjs test nextest run -p demo-core --test runtime_suite -E 'test(baz::) & test(qux::)'
`;
  const { commands } = parseVerifyWinCommands(wf);
  assert.equal(isTestFileCoveredByWinCommands({ pkg: "demo-core", target: "runtime_suite", modulePath: ["foo"] }, commands), false);
  assert.equal(isTestFileCoveredByWinCommands({ pkg: "demo-core", target: "runtime_suite", modulePath: ["bar"] }, commands), false);
  assert.equal(isTestFileCoveredByWinCommands({ pkg: "demo-core", target: "runtime_suite", modulePath: ["baz"] }, commands), false);
});

test("7. PowerShell 反引号与 Bash 反斜杠续行正确合并，--lib/--doc/--bins 不误判整包覆盖（P0-3 / P1-6 回归）", () => {
  const wf = `
jobs:
  verify-win: # trailing comment
    steps:
      - run: |
          node scripts/invoke-rust-target.mjs test nextest run --profile ci -p demo-core \`
            --lib --no-fail-fast
          cargo test -p demo-core --doc
          cargo test -p demo-core --bins
          node scripts/invoke-rust-target.mjs test nextest run --profile ci \\
            -p demo-core --test runtime_suite -E 'test(sub::)'
`;
  const { foundJob, commands } = parseVerifyWinCommands(wf);
  assert.equal(foundJob, true);
  assert.equal(commands.length, 4);
  assert.equal(isTestFileCoveredByWinCommands({ pkg: "demo-core", target: "other_suite", modulePath: ["x"] }, commands), false);
  assert.equal(isTestFileCoveredByWinCommands({ pkg: "demo-core", target: "runtime_suite", modulePath: ["sub", "foo"] }, commands), true);
});

test("8. parseTestFileIdentity 正确映射嵌套子模块、sub/mod.rs 与 suite/main.rs（P1-5 回归）", () => {
  assert.deepEqual(
    parseTestFileIdentity("crates/demo-core/tests/runtime_suite/sub/foo.rs", "/nonexistent").modulePath,
    ["sub", "foo"],
  );
  assert.deepEqual(
    parseTestFileIdentity("crates/demo-core/tests/runtime_suite/sub/mod.rs", "/nonexistent").modulePath,
    ["sub"],
  );
  assert.deepEqual(
    parseTestFileIdentity("crates/demo-core/tests/runtime_suite/main.rs", "/nonexistent").modulePath,
    [],
  );
});

test("9. 临时仓库正负样本：覆盖则 PASS，漏配或空 verify-win 则 fail-closed FAIL", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "win-guard-spec-"));
  try {
    fs.mkdirSync(path.join(tmp, "crates/demo-core/tests/runtime_suite"), { recursive: true });
    fs.mkdirSync(path.join(tmp, ".github/workflows"), { recursive: true });
    fs.writeFileSync(
      path.join(tmp, "crates/demo-core/Cargo.toml"),
      '[package]\nname = "demo-core"\nversion = "0.1.0"\n',
    );
    fs.writeFileSync(
      path.join(tmp, "crates/demo-core/tests/runtime_suite/covered_win.rs"),
      "#[test]\nfn t() { if cfg!(windows) { assert!(true); } }\n",
    );
    fs.writeFileSync(
      path.join(tmp, "crates/demo-core/tests/runtime_suite/noop_skip.rs"),
      "fn f(x: i32) { #[cfg(not(unix))] { let _ = x; } }\n",
    );
    const workflow = `
jobs:
  verify-win:
    runs-on: windows-latest
    steps:
      - run: |
          node scripts/invoke-rust-target.mjs test nextest run --profile ci --lib -p demo-core
          node scripts/invoke-rust-target.mjs test nextest run --profile ci -p demo-core --test runtime_suite -E 'test(covered_win::)' --no-fail-fast
  verify:
    runs-on: ubuntu-latest
`;
    fs.writeFileSync(path.join(tmp, ".github/workflows/ci.yml"), workflow);

    const okRes = runWindowsTestGuard({ repoRoot: tmp });
    assert.equal(okRes.ok, true);
    assert.equal(okRes.required.length, 1);
    assert.equal(okRes.exempted.length, 1);

    fs.writeFileSync(
      path.join(tmp, "crates/demo-core/tests/runtime_suite/uncovered_win.rs"),
      "#[cfg(windows)]\n#[test]\nfn win_only() { assert_eq!(1, 1); }\n",
    );
    const failRes = runWindowsTestGuard({ repoRoot: tmp });
    assert.equal(failRes.ok, false);
    assert.equal(failRes.uncovered.length, 1);
    assert.equal(failRes.uncovered[0].file, "crates/demo-core/tests/runtime_suite/uncovered_win.rs");

    // 空 verify-win 必须 fail-closed
    fs.writeFileSync(path.join(tmp, ".github/workflows/ci.yml"), "jobs:\n  verify-win:\n    steps:\n      - run: echo hi\n");
    const emptyRes = runWindowsTestGuard({ repoRoot: tmp });
    assert.equal(emptyRes.ok, false);
    assert.ok(emptyRes.error?.includes("未解析到任何测试命令"));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

if (!process.exitCode) {
  console.log(`check-windows-test-guard.spec: PASS (${passed}/${passed})`);
}

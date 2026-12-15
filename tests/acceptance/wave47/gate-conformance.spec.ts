/**
 * Wave-47 · 双引擎一致性（conformance）
 *
 * CI 在 GitHub runner 上跑仓库内引擎 `scripts/observability/gate.mjs`（runner 无本机 skill），
 * 本机则跑权威器 `audit-diff.sh`。**引擎可以有两份，判定口径不能有两份** ——
 * 本套件用同一批夹具同时喂给两个引擎，断言退出码逐例一致。
 *
 * 若哪天一致性破了，说明有人改了一边而没改另一边，必须以权威器为准修正仓库内引擎。
 */
import { describe, it, expect } from "vitest";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const AUDIT_DIFF = path.join(
  os.homedir(),
  ".agents/skills/observability-onboarding/scripts/audit-diff.sh"
);
const GATE = path.resolve(__dirname, "../../../scripts/observability/gate.mjs");
const skillAvailable = fs.existsSync(AUDIT_DIFF);

const DECL = `service: conformance-svc
kind: desktop
reviewed_at: "2026-10-26"
dimensions:
  tracing:
    applicable: false
    reason: n/a
  metrics:
    applicable: false
    reason: n/a
  logs:
    applicable: false
    reason: n/a
  issues:
    applicable: false
    reason: n/a
enforcement_points:
  test_ep:
    path: src/ep.ts
    guarantees:
      - timeout
    forbidden_in_other_files:
      - pattern: "\\\\bforbidden_call\\\\b"
        hint: 只能在收口点实现
`;

function sh(cmd, args, cwd) {
  try {
    const stdout = execFileSync(cmd, args, { cwd, encoding: "utf-8", stdio: "pipe" });
    return { code: 0, out: stdout };
  } catch (err) {
    return {
      code: err.status ?? -1,
      out: `${err.stdout ?? ""}${err.stderr ?? ""}`
    };
  }
}

/** 建一个最小仓库：基线提交含声明 + 收口点文件。 */
function makeFixture() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "wave47-conformance-"));
  execFileSync("git", ["init", "-b", "main", dir], { stdio: "ignore" });
  execFileSync("git", ["config", "user.email", "t@t.local"], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["config", "user.name", "T"], { cwd: dir, stdio: "ignore" });

  fs.mkdirSync(path.join(dir, "docs"), { recursive: true });
  fs.mkdirSync(path.join(dir, "src"), { recursive: true });
  fs.writeFileSync(path.join(dir, "docs/observability.yaml"), DECL, "utf-8");
  fs.writeFileSync(path.join(dir, "src/ep.ts"), Array.from({ length: 20 }, (_, i) => `line${i + 1}`).join("\n") + "\n", "utf-8");

  execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
  execFileSync("git", ["commit", "-m", "baseline [decl-change-approved]"], { cwd: dir, stdio: "ignore" });
  return dir;
}

function runBoth(dir) {
  const authoritative = sh("bash", [AUDIT_DIFF, "--repo", dir], dir);
  // GATE_BASE=HEAD ⇒ 只看工作区改动，与权威器默认口径对齐
  const repoGate = (() => {
    try {
      const stdout = execFileSync("node", [GATE], {
        cwd: dir,
        encoding: "utf-8",
        stdio: "pipe",
        env: { ...process.env, GATE_REPO: dir, GATE_BASE: "HEAD" }
      });
      return { code: 0, out: stdout };
    } catch (err) {
      return { code: err.status ?? -1, out: `${err.stdout ?? ""}${err.stderr ?? ""}` };
    }
  })();
  return { authoritative, repoGate };
}

describe.skipIf(!skillAvailable)("wave47 双引擎一致性（gate.mjs vs audit-diff.sh）", () => {
  it("C1: 干净工作树 → 两引擎均放行（exit 0）", () => {
    const dir = makeFixture();
    try {
      const { authoritative, repoGate } = runBoth(dir);
      expect(authoritative.code).toBe(0);
      expect(repoGate.code).toBe(0);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("C2: 非收口点出现 forbidden pattern → 两引擎均拦截（exit 2）", () => {
    const dir = makeFixture();
    try {
      fs.writeFileSync(path.join(dir, "src/rogue.ts"), "export function x() { forbidden_call(); }\n", "utf-8");
      const { authoritative, repoGate } = runBoth(dir);
      expect(authoritative.code).toBe(2);
      expect(repoGate.code).toBe(2);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("C3: 收口点被删除 → 两引擎均拦截（exit 2）", () => {
    const dir = makeFixture();
    try {
      fs.rmSync(path.join(dir, "src/ep.ts"));
      const { authoritative, repoGate } = runBoth(dir);
      expect(authoritative.code).toBe(2);
      expect(repoGate.code).toBe(2);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("C4: 收口点自身命中自己的 pattern → 两引擎均放行（豁免一致）", () => {
    const dir = makeFixture();
    try {
      fs.appendFileSync(path.join(dir, "src/ep.ts"), "function w() { forbidden_call(); }\n", "utf-8");
      const { authoritative, repoGate } = runBoth(dir);
      expect(authoritative.code).toBe(0);
      expect(repoGate.code).toBe(0);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("C5: 未跟踪目录符号链接不触发 EISDIR → 两引擎均放行（exit 0）", () => {
    const dir = makeFixture();
    const targetDir = fs.mkdtempSync(path.join(os.tmpdir(), "wave47-symlink-target-"));
    try {
      fs.symlinkSync(targetDir, path.join(dir, "node_modules"));
      const { authoritative, repoGate } = runBoth(dir);
      expect(authoritative.code).toBe(0);
      expect(repoGate.code).toBe(0);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
      fs.rmSync(targetDir, { recursive: true, force: true });
    }
  });
});

/**
 * D1（声明批准）语义回归：这三条锁死 gate.mjs 的判定口径，
 * 因为「逐提交全查」与「任一提交带口令」两个极端都出过问题（前者历史全红、后者可绕过）。
 */
describe("wave47 D1 声明批准语义（仓库内引擎）", () => {
  function fixtureWithBase() {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "wave47-d1-"));
    execFileSync("git", ["init", "-q", "-b", "main", dir], { stdio: "ignore" });
    execFileSync("git", ["config", "user.email", "t@t.local"], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["config", "user.name", "T"], { cwd: dir, stdio: "ignore" });
    fs.mkdirSync(path.join(dir, "docs"), { recursive: true });
    fs.mkdirSync(path.join(dir, "src"), { recursive: true });
    fs.writeFileSync(path.join(dir, "docs/observability.yaml"), DECL, "utf-8");
    fs.writeFileSync(path.join(dir, "src/ep.ts"), "line1\nline2\n", "utf-8");
    execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["commit", "-qm", "baseline"], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["checkout", "-q", "-b", "feat"], { cwd: dir, stdio: "ignore" });
    return dir;
  }

  function commitDecl(dir, message) {
    fs.appendFileSync(path.join(dir, "docs/observability.yaml"), `# ${message}\n`, "utf-8");
    execFileSync("git", ["add", "."], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["commit", "-qm", message], { cwd: dir, stdio: "ignore" });
  }

  function runGate(dir) {
    try {
      const stdout = execFileSync("node", [GATE], {
        cwd: dir,
        encoding: "utf-8",
        stdio: "pipe",
        env: { ...process.env, GATE_REPO: dir, GATE_BASE: "main" }
      });
      return { code: 0, out: stdout };
    } catch (err) {
      return { code: err.status ?? -1, out: `${err.stdout ?? ""}${err.stderr ?? ""}` };
    }
  }

  // B248：各用例均含多次真实 git 子进程；Windows runner 首次/高负载下 git 调用可能 >5s（CI 实测 D1-b/D1-c 超时）。
  // 显式统一给 30s 预算（不改变断言口径，只放宽执行时限）。
  it(
    "D1-a: 唯一一次声明改动未批准 → 拦截",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: unapproved");
        expect(runGate(dir).code).toBe(2);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );

  it(
    "D1-b: 早期历史改动未批准、最后一次已批准 → 放行（不因历史全红）",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: legacy unapproved");
        commitDecl(dir, "docs: approved [decl-change-approved]");
        expect(runGate(dir).code).toBe(0);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );

  it(
    "D1-c: 先批准再追加未批准改动 → 拦截（不可搭便车）",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: approved [decl-change-approved]");
        commitDecl(dir, "docs: sneaky unapproved");
        expect(runGate(dir).code).toBe(2);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );

  /**
   * 构造 GitHub `pull_request` 事件检出的 `refs/pull/N/merge` 形态：
   *
   *   main ──o──o (main 停在 merge 的第一父，即 base)
   *          \
   *           feat ──o  (声明改动)
   *                \
   *                 HEAD = merge commit（自动生成，消息无口令）
   *
   * 两个关键构造点：
   * 1. **base 侧也必须动过声明**。只有 merge 结果树与两个父都不同，git 的历史
   *    简化（`git log -- <path>` 默认 --simplify-history）才不会把 merge commit
   *    省略掉——这正是线上 PR #282 的真实形态（main 侧已有他人的声明改动）。
   * 2. **merge 后必须把 main 拨回第一父**。否则 `main..HEAD` 是空区间，
   *    `changedFiles()` 拿不到声明改动，D1 直接空转，测出来是假绿。
   */
  function mergeIntoMain(dir, message) {
    execFileSync("git", ["checkout", "-q", "main"], { cwd: dir, stdio: "ignore" });
    const decl = path.join(dir, "docs/observability.yaml");
    // base 侧改文件头部（不与 feat 侧的追加行冲突，保证 auto-merge 成功）
    fs.writeFileSync(decl, `# main-side-touch\n${fs.readFileSync(decl, "utf-8")}`, "utf-8");
    execFileSync("git", ["commit", "-qam", "docs: main side decl touch [decl-change-approved]"], {
      cwd: dir,
      stdio: "ignore",
    });
    execFileSync("git", ["merge", "-q", "--no-ff", "feat", "-m", message], {
      cwd: dir,
      stdio: "ignore",
    });
    // HEAD 留在 merge commit（detached，与线上检出 merge ref 一致），
    // main 退回第一父 = 「base 指向 main、HEAD 是 merge commit」。
    execFileSync("git", ["checkout", "-q", "--detach"], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["branch", "-f", "main", "HEAD^1"], { cwd: dir, stdio: "ignore" });
  }

  it(
    "D1-d: 已批准的声明改动 + 之后一层无口令 merge commit（GitHub merge ref）→ 放行",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: approved [decl-change-approved]");
        mergeIntoMain(dir, "Merge feat into main");
        // 前置断言：HEAD 确实是双父 merge commit，夹具形态没跑偏
        const parents = execFileSync("git", ["rev-list", "--parents", "-1", "HEAD"], {
          cwd: dir,
          encoding: "utf-8",
        })
          .trim()
          .split(/\s+/).length;
        expect(parents).toBe(3); // 自身 + 2 个父
        expect(runGate(dir).code).toBe(0);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );

  it(
    "D1-e: merge commit 之后再追加未批准的真实声明改动 → 仍拦截（--no-merges 不打穿搭便车防线）",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: approved [decl-change-approved]");
        mergeIntoMain(dir, "Merge feat into main");
        // 切回 feat 继续提交：等价于「PR 分支上又推了一个未批准的声明改动」，
        // 再被 merge 一次。此时区间内最后一次真实改动仍是未批准的那一个。
        execFileSync("git", ["checkout", "-q", "feat"], { cwd: dir, stdio: "ignore" });
        commitDecl(dir, "docs: sneaky unapproved after merge");
        mergeIntoMain(dir, "Merge feat into main (2nd)");
        expect(runGate(dir).code).toBe(2);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );
  /**
   * 静态口径一致性：workflow 内联的 D1「最后一次改动」选取必须与 `gate.mjs` 同口径。
   *
   * 为什么需要这条：`observability-gate.yml` 里有一份**内联复制**的 `LATEST=` 计算，供
   * 「runner 有 skill ⇒ 走权威器 `audit-diff.sh`」那条分支使用。`gate.mjs` 与它天然是两份
   * 调用点（`--decl-approved` 是权威器入参，调用方必须自己算口令位），删不掉任何一份。
   * 于是口径漂移只能靠断言守住：`gate.mjs` 已加 `--no-merges`（ADR 2026-12-15），
   * 内联那份若漏加，带 skill 的 runner 会重新选中 merge commit 并假红（PR #282 实测：
   * 日志里 `declaration changed in 4be9f8ae…; flag=none`，`4be9f8ae` 就是 merge commit）。
   */
  it("D1-f: workflow 内联与 gate.mjs 都按 --cc 判「merge 是否自带内容」（口径同源）", () => {
    const workflow = fs.readFileSync(
      path.resolve(__dirname, "../../../.github/workflows/observability-gate.yml"),
      "utf-8"
    );
    const gate = fs.readFileSync(GATE, "utf-8");

    // 两处都必须用 combined diff 判定「merge 是否自带内容」——这是区分 clean auto-merge
    // 与冲突解决/evil merge 的唯一判据。任一处退回「一刀切 --no-merges」都会打穿 D1 契约。
    expect(workflow, "workflow 内联必须用 git diff-tree --cc 判 merge 自带内容").toContain(
      "diff-tree --cc"
    );
    expect(gate, "gate.mjs 必须用 diff-tree --cc 判 merge 自带内容").toContain('"diff-tree", "--cc"');

    // 反向断言：两处都不得再出现「一刀切跳过 merge」的写法。
    const flatNoMerges = /git log\b[^\n]*--no-merges/;
    expect(flatNoMerges.test(workflow), "workflow 不得退回一刀切 --no-merges").toBe(false);
    expect(flatNoMerges.test(gate), "gate.mjs 不得退回一刀切 --no-merges").toBe(false);
  });

  /**
   * 构造「冲突解决时手改声明」的 merge commit（evil merge / conflict-resolution merge）。
   *
   * 与 `mergeIntoMain` 的关键差别：merge 用 `--no-commit` 停下，**在合并结果上追加一行
   * 未批准内容**再提交 ⇒ 该 merge 自身对声明文件有 combined diff，必须参与口令判定。
   * 这是 headless review P1 blocker 的场景：一刀切 `--no-merges` 会跳过它、退而选中更早的
   * 已批准提交，于是未批准内容被静默放行。
   */
  function mergeWithConflictResolution(dir, message, extraLine) {
    execFileSync("git", ["checkout", "-q", "main"], { cwd: dir, stdio: "ignore" });
    const decl = path.join(dir, "docs/observability.yaml");
    fs.writeFileSync(decl, `# main-side-touch\n${fs.readFileSync(decl, "utf-8")}`, "utf-8");
    execFileSync("git", ["commit", "-qam", "docs: main side decl touch [decl-change-approved]"], {
      cwd: dir,
      stdio: "ignore",
    });
    execFileSync("git", ["checkout", "-q", "feat"], { cwd: dir, stdio: "ignore" });
    // --no-commit：让 merge 停在合并结果上，便于模拟「解决冲突时手改声明」
    try {
      execFileSync("git", ["merge", "--no-commit", "--no-ff", "main"], { cwd: dir, stdio: "ignore" });
    } catch {
      // 冲突时 merge 返回非零是预期的，合并结果仍在工作树里
    }
    fs.appendFileSync(decl, `${extraLine}\n`, "utf-8");
    execFileSync("git", ["add", "docs/observability.yaml"], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["commit", "-qm", message], { cwd: dir, stdio: "ignore" });
    // HEAD 留在 merge commit，main 退回第一父（与线上检出 merge ref 一致）
    execFileSync("git", ["checkout", "-q", "--detach"], { cwd: dir, stdio: "ignore" });
    execFileSync("git", ["branch", "-f", "main", "HEAD^1"], { cwd: dir, stdio: "ignore" });
  }

  it(
    "D1-g: 已批准改动 + 冲突解决时追加未批准内容的 merge commit（消息无口令）→ 必须拦截",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: approved [decl-change-approved]");
        mergeWithConflictResolution(dir, "Merge main into feat", "# unapproved merge resolution");
        // 前置断言：HEAD 是双父 merge，且它自身对声明文件有 combined diff（夹具形态正确）
        const parents = execFileSync("git", ["rev-list", "--parents", "-1", "HEAD"], {
          cwd: dir,
          encoding: "utf-8",
        })
          .trim()
          .split(/\s+/).length;
        expect(parents).toBe(3);
        const cc = execFileSync("git", ["diff-tree", "--cc", "-r", "HEAD", "--", "docs/observability.yaml"], {
          cwd: dir,
          encoding: "utf-8",
        }).trim().split("\n").filter(Boolean);
        expect(cc.length, "夹具必须让 merge 自身带 combined diff 块").toBeGreaterThan(1);
        // 核心断言：一刀切 --no-merges 会 exit 0（放过），正确判据必须 exit 2
        expect(runGate(dir).code, "evil merge 引入的未批准声明改动必须被拦").toBe(2);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );

  it(
    "D1-h: 同上但 merge commit 消息带口令 → 放行（不是把所有自带内容的 merge 一律拦死）",
    () => {
      const dir = fixtureWithBase();
      try {
        commitDecl(dir, "docs: approved [decl-change-approved]");
        mergeWithConflictResolution(
          dir,
          "Merge main into feat [decl-change-approved]",
          "# approved merge resolution"
        );
        expect(runGate(dir).code, "自带内容但已显式批准的 merge 应放行").toBe(0);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
    30_000,
  );
});

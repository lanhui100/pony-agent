#!/usr/bin/env node
// ============================================================
// check-actions-policy.mjs —— 仓库 Actions 事件策略 × workflow 触发声明的一致性门禁
//
// 为什么需要这条门（真源 ADR：.agents/notes/implemented/bug-fix/
// 2026-12-16-actions-event-policy-blocks-workflow-run.md）：
// 仓库存在 restrict_action_events 策略（当前 id 34251），把 pr-review.yml 允许的事件
// 钉在白名单里。这份策略住在 GitHub 仓库设置中，**不在代码里**：改 workflow 触发的人
// 看不到它，改策略的人看不到 workflow。于是 #298 给 pr-review.yml 加了 workflow_run
// 触发却没同步白名单，`workflow_run` 段连续 15 次 startup_failure（0 job、无日志、
// 不可重跑）——文件语法完全正确，actionlint 也 exit 0。
//
// 这种跨边界依赖结构上不可能靠 review 兜住，只能靠机器逐项比对。
//
// 用法：
//   node scripts/check-actions-policy.mjs              # 判定（缺项 exit 1）
//   node scripts/check-actions-policy.mjs --json       # 一行机读 JSON
//   node scripts/check-actions-policy.mjs --selftest   # 纯本地正负样本自检（不联网）
//
// 退出码（冻结）：0 = 一致或跳过；1 = 存在未被白名单覆盖的触发事件；
//   2 = fail-closed（无法判定：策略读取失败/形状意外，不猜、不放行）。
//
// 权限现实（决定了本门禁的落点）：`GET /actions/policies` 是**仓库管理员**级端点，
// CI 里的 `GITHUB_TOKEN` 读不到（403）。因此本门禁的**全量判定只能在有 admin 的
// 本地/推送前跑**；CI 只跑 `--selftest`（纯本地正负样本，零网络）。这不是妥协而是
// 事实分工：这条依赖的本质是「改 workflow 的人必须有权限看到策略」。
// 403/404 归为 `unauthorized`（exit 0 + 大声提示须本地跑），避免 CI 永久红。
//
// 跳过条件（明确且窄）：无 `gh` CLI、无 admin 权限、或仓库没有任何
// restrict_action_events 策略。后者的语义是「本仓未启用该限制」——此时 workflow 的
// 任何触发都不受白名单约束，没有可校验的承诺。跳过必须打印理由，不允许静默 exit 0。

import { execFileSync, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");

/** 需要与策略比对的 workflow 文件（相对仓库根）。
 *  新增受 restrict_action_events 约束的 workflow 时，把它加进这张表——
 *  漏加会让该文件静默脱管，故表本身也要有自检（见 --selftest 的 S2）。 */
const GUARDED_WORKFLOWS = [".github/workflows/pr-review.yml"];

/**
 * 从 workflow YAML 的 `on:` 段提取触发事件名。
 *
 * 不引入 YAML 依赖（本仓 scripts/ 一律零依赖，见 ADR
 * 2026-08-30-single-file-zero-dependency-cli 的同类理由）：`on:` 段在 GitHub workflow
 * 里结构极简（事件名是 key，值是 null / 数组 / 对象），按缩进逐行扫足够，且比通用
 * YAML 解析更能对「缩进错位」这类真实故障直接报错。
 *
 * @param {string} text workflow 文件全文
 * @returns {string[]} 事件名（保持文件内出现顺序，便于报错定位）
 */
export function extractWorkflowEvents(text) {
  const lines = text.split(/\r?\n/);
  const events = [];
  let onIndent = -1;
  let childIndent = -1;

  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i];
    if (/^\s*#/.test(raw) || raw.trim() === "") continue;
    const indent = raw.length - raw.trimStart().length;
    const trimmed = raw.trim();

    if (onIndent === -1) {
      // 顶层 `on:`（GitHub 也接受引号形式 `"on":`）
      const m = /^(?:on|"on"|'on'):\s*(.*)$/.exec(trimmed);
      if (indent === 0 && m) {
        const inline = m[1].trim();
        if (inline && !inline.startsWith("#")) {
          // `on: push` / `on: [push, pull_request]` 的内联形式
          const bracket = /^\[(.*)\]$/.exec(inline);
          if (bracket) {
            for (const part of bracket[1].split(",")) {
              const name = part.trim().replace(/^["']|["']$/g, "");
              if (name) events.push(name);
            }
          } else {
            events.push(inline.replace(/^["']|["']$/g, ""));
          }
          return events;
        }
        onIndent = indent;
      }
      continue;
    }

    // 已进入 `on:` 段：缩进回退到同级或更浅即结束
    if (indent <= onIndent) break;
    if (childIndent === -1) childIndent = indent;
    if (indent !== childIndent) continue;

    // 块状列表形态 `on:` / `  - push`：旧实现只认映射键，这种合法写法会被判
    // 「未解析出任何 on: 事件」而误报 violation。这里补上列表项识别。
    const listItem = /^-\s+([\w-]+)\s*(?:#.*)?$/.exec(trimmed);
    if (listItem) {
      events.push(listItem[1]);
      continue;
    }

    // 键允许带引号：`"workflow_run":` / `'workflow_run':`（YAML 合法写法）。
    // 旧实现只认裸键 ⇒ 带引号的 `workflow_run` 会被**静默丢弃**（假阴性方向），
    // 恰好是最危险的一种：漏掉的正是那条需要被白名单覆盖的事件。
    const m = /^["']?([A-Za-z_][A-Za-z0-9_-]*)["']?\s*:/.exec(trimmed);
    if (m) events.push(m[1]);
  }

  return events;
}

/**
 * 判断策略是否把某事件放行。
 * @param {{allowed_events?: string[]}} params restrict_action_events 规则参数
 * @param {string} event
 */
export function isEventAllowed(params, event) {
  const allowed = params?.allowed_events;
  return Array.isArray(allowed) && allowed.includes(event);
}

function runGh(args) {
  return execFileSync("gh", args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
}

function loadPolicies() {
  const raw = runGh(["api", "repos/{owner}/{repo}/actions/policies"]);
  const parsed = JSON.parse(raw);
  if (!Array.isArray(parsed?.policies)) {
    throw new Error("actions/policies 返回缺少 policies 数组（形状意外）");
  }
  return parsed.policies;
}

function loadPolicyDetail(id) {
  return JSON.parse(runGh(["api", `repos/{owner}/{repo}/actions/policies/${id}`]));
}

/** 主判定：返回 { status, findings[], notes[] }，status ∈ ok|violation|undecidable|skipped
 *
 * `policies` 是列表接口的条目，**只有元数据**（name/target/enforcement…）：
 * `rules` 与 `conditions` 必须再逐个读详情才能拿到。早期版本直接在列表条目上过滤
 * `rules`，于是永远得到空集、永久静默跳过——这条门禁自己成了假阴性的教科书案例
 * （本地实测才发现：`GET /actions/policies` 的条目 keys 不含 rules）。
 * 现在改为「先读全部详情，再判断有没有 restrict_action_events」。 */
function evaluate(policies, workflowTexts, loadDetail = loadPolicyDetail) {
  const findings = [];
  const notes = [];

  const details = policies.map((p) => loadDetail(p.id));
  const restricting = details.filter((d) =>
    (d?.rules ?? []).some((r) => r?.type === "restrict_action_events"),
  );
  if (restricting.length === 0) {
    notes.push("仓库未启用 restrict_action_events 策略 ⇒ 无事件白名单可校验，跳过");
    return { status: "skipped", findings, notes };
  }

  // 覆盖计数（P1 审查 `policy-coverage-vacuous-ok`）：策略存在但没有任何受保护 workflow
  // 命中它的 include 时，下面的循环体一次都不执行，旧实现会返回 `ok` 并打印「触发声明与
  // 事件白名单一致」——从未比较过任何事件却宣称一致。策略是在代码之外被改的，这种「零命中」
  // 只能说明**本门禁看不见它**，属不可判定，不是通过。
  let matchedPairs = 0;

  for (const detail of restricting) {
    const policy = detail;
    const include = detail?.conditions?.workflow_path?.include ?? [];
    const exclude = detail?.conditions?.workflow_path?.exclude ?? [];
    const params = (detail.rules ?? []).find((r) => r?.type === "restrict_action_events")
      ?.parameters;
    if (!params) {
      return {
        status: "undecidable",
        findings,
        notes: [...notes, `策略 ${policy.id} 缺 restrict_action_events 参数（形状意外）`],
      };
    }

    // include 里出现无法与受保护表精确对上的模式（通配符 / 未纳管路径）⇒ 显式报出。
    // 静默 continue 会让「策略改宽成 .github/workflows/*」这类变更完全逃过本门禁。
    for (const pattern of include) {
      if (!GUARDED_WORKFLOWS.includes(pattern)) {
        findings.push(
          `策略 ${policy.id} 的 include 含 \`${pattern}\`，无法与受保护 workflow 表精确对应` +
            `（受保护表：[${GUARDED_WORKFLOWS.join(", ")}]）⇒ 该模式覆盖的 workflow 未受本门禁看守`,
        );
      }
    }

    for (const wf of GUARDED_WORKFLOWS) {
      const matched =
        include.some((pattern) => pattern === wf) && !exclude.some((pattern) => pattern === wf);
      if (!matched) continue;
      matchedPairs += 1;

      const text = workflowTexts.get(wf);
      if (text === undefined) {
        findings.push(
          `${wf} 受策略 ${policy.id} 约束，但文件缺失或无法读取（fail-closed：不放行）`,
        );
        continue;
      }
      const declared = extractWorkflowEvents(text);
      if (declared.length === 0) {
        findings.push(`${wf} 未解析出任何 on: 触发事件（解析失败即不放行）`);
        continue;
      }
      for (const event of declared) {
        if (!isEventAllowed(params, event)) {
          findings.push(
            `${wf} 声明了触发事件 \`${event}\`，但策略 ${policy.id} 的 allowed_events ` +
              `= [${(params.allowed_events ?? []).join(", ")}] 未包含它 ⇒ 该事件触发的 run ` +
              `会在创建阶段 startup_failure（0 job、无日志、不可重跑）`,
          );
        }
      }
      notes.push(
        `${wf} × 策略 ${policy.id}：声明 [${declared.join(", ")}] 全部在白名单内`,
      );
    }
  }

  if (findings.length > 0) return { status: "violation", findings, notes };
  if (matchedPairs === 0) {
    return {
      status: "undecidable",
      findings,
      notes: [
        ...notes,
        "存在 restrict_action_events 策略，但没有任何受保护 workflow 命中其 include ⇒ " +
          "无法判定一致性（不是通过）",
      ],
    };
  }
  return { status: "ok", findings, notes };
}

// ---------------------------------------------------------------- selftest

function selftest() {
  const cases = [];
  const check = (name, actual, expected) => {
    const ok = JSON.stringify(actual) === JSON.stringify(expected);
    cases.push({ name, ok, actual, expected });
  };

  // S1: 块状 on: 段提取
  check(
    "S1 块状 on: 提取事件名",
    extractWorkflowEvents(
      ["name: X", "on:", "  pull_request_target:", "    types: [opened]", "  workflow_run:", "    workflows: [\"CI\"]", "jobs:", "  a:", "    runs-on: x"].join("\n"),
    ),
    ["pull_request_target", "workflow_run"],
  );

  // S2: 内联 on: push
  check("S2 内联 on: push", extractWorkflowEvents("on: push\njobs:\n"), ["push"]);

  // S3: 内联数组形式
  check(
    "S3 内联数组 on: [push, pull_request]",
    extractWorkflowEvents("on: [push, pull_request]\njobs:\n"),
    ["push", "pull_request"],
  );

  // S4: 不在 on: 段里的键不得被误采（jobs 下的同名 key 是典型陷阱）
  check(
    "S4 只取 on: 段、遇同级缩进即停",
    extractWorkflowEvents("on:\n  push:\n    branches: [main]\njobs:\n  push:\n    runs-on: x\n"),
    ["push"],
  );

  // S17: 带引号的事件键不得被静默丢弃（假阴性方向最危险：漏的正是该被覆盖的事件）
  check(
    "S17 带引号的事件键 \"workflow_run\": 不丢",
    extractWorkflowEvents(["name: X", "on:", '  "pull_request_target":', "  'workflow_run':", "jobs:", "  a:", "    runs-on: x"].join("\n")),
    ["pull_request_target", "workflow_run"],
  );

  // S18: 块状列表形态 `on:` / `  - push`（合法 YAML，旧实现会误报「未解析出任何事件」）
  check(
    "S18 块状列表 on: / - push 被识别",
    extractWorkflowEvents(["name: X", "on:", "  - push", "  - workflow_run", "jobs:", "  a:", "    runs-on: x"].join("\n")),
    ["push", "workflow_run"],
  );

  // S5: 白名单判定正样本
  check("S5 白名单命中", isEventAllowed({ allowed_events: ["a", "b"] }, "b"), true);

  // S6: 白名单判定负样本（本次故障的形态）
  check(
    "S6 白名单未命中（#298 的 workflow_run 缺失形态）",
    isEventAllowed({ allowed_events: ["pull_request_target"] }, "workflow_run"),
    false,
  );

  // S7: 参数缺失不得当成放行
  check("S7 参数缺失 → 不放行", isEventAllowed(undefined, "workflow_run"), false);

  // S10/S11/S12: 判定层正负样本（注入策略详情，不联网）——这三条锁的是「门禁真的会红」，
  // 否则上面 S5/S6 只证明了判定函数本身，证明不了接线正确（早期版本正是接线错了：
  // 在列表条目上过滤 rules，永远跳过，而 S5/S6 全绿）。
  const wfText = ["name: X", "on:", "  pull_request_target:", "  workflow_run:", "jobs:", "  a:", "    runs-on: x"].join("\n");
  const wfMap = new Map([[GUARDED_WORKFLOWS[0], wfText]]);
  const mkPolicy = (allowed) => ({
    id: 1,
    conditions: { workflow_path: { include: [GUARDED_WORKFLOWS[0]], exclude: [] } },
    rules: [{ type: "restrict_action_events", parameters: { allowed_events: allowed } }],
  });

  // S10: 白名单齐全 → ok
  check(
    "S10 判定层：白名单齐全 → ok",
    evaluate([{ id: 1 }], wfMap, () => mkPolicy(["pull_request_target", "workflow_run"])).status,
    "ok",
  );

  // S11: 缺 workflow_run（#298 的真实故障形态）→ violation
  check(
    "S11 判定层：缺 workflow_run → violation",
    evaluate([{ id: 1 }], wfMap, () => mkPolicy(["pull_request_target"])).status,
    "violation",
  );

  // S12: 无 restrict_action_events 策略 → skipped（不是 ok，不能冒充通过）
  check(
    "S12 判定层：无限制策略 → skipped",
    evaluate([{ id: 1 }], wfMap, () => ({ id: 1, rules: [] })).status,
    "skipped",
  );

  // S13/S14/S15：锁 P1 审查 `policy-coverage-vacuous-ok` —— 零命中/未纳管模式不得判 ok。
  const mkPolicyWithInclude = (include, allowed) => ({
    id: 1,
    conditions: { workflow_path: { include, exclude: [] } },
    rules: [{ type: "restrict_action_events", parameters: { allowed_events: allowed } }],
  });

  // S13: include 用 glob（无任何精确命中）⇒ 必须非 ok（旧实现返回 ok 并打印「一致」）
  check(
    "S13 判定层：include 为 glob → 非 ok",
    evaluate([{ id: 1 }], wfMap, () => mkPolicyWithInclude([".github/workflows/*"], ["pull_request_target", "workflow_run"])).status,
    "violation",
  );

  // S14: include 指向未纳入 GUARDED_WORKFLOWS 的 workflow ⇒ 必须非 ok
  check(
    "S14 判定层：include 指向未纳管 workflow → 非 ok",
    evaluate([{ id: 1 }], wfMap, () => mkPolicyWithInclude([".github/workflows/ci.yml"], ["pull_request_target"])).status,
    "violation",
  );

  // S15: include 为空（策略存在但覆盖为空）⇒ 零命中，必须 undecidable 而非 ok
  check(
    "S15 判定层：include 为空 → undecidable（零命中不冒充通过）",
    evaluate([{ id: 1 }], wfMap, () => mkPolicyWithInclude([], ["pull_request_target"])).status,
    "undecidable",
  );

  // S8: 受保护 workflow 表非空（空表会让整条门禁静默失效）
  cases.push({
    name: "S8 GUARDED_WORKFLOWS 非空",
    ok: GUARDED_WORKFLOWS.length > 0,
    actual: GUARDED_WORKFLOWS,
    expected: "non-empty",
  });

  // S9: 受保护文件必须真实存在（表里写错路径 = 静默脱管）
  for (const wf of GUARDED_WORKFLOWS) {
    const exists = fs.existsSync(path.join(REPO_ROOT, wf));
    cases.push({ name: `S9 受保护文件存在: ${wf}`, ok: exists, actual: exists, expected: true });
  }

  // S16：锁 P1 审查 `entry-guard-url-path-mismatch-silent-noop` —— 直接调用必须真有输出。
  // 旧入口守卫比 `import.meta.url` 与 `file://${path.resolve(...)}` 字符串，在含空格/中文/
  // Windows/软链接路径下永不相等 ⇒ main() 从不执行、静默 exit 0。这条用例子进程调用脚本，
  // 断言 stdout 非空且退出码为 0，防止再次退化成「静默无操作却报绿」。
  // 子进程带哨兵 argv：否则它会再跑 selftest → 再 spawn → 无限递归。
  // 用 argv 而不是环境变量：新增 PONY_* 环境变量要登记 docs/contracts/env-vars.json
  // （env:check 门禁会判红），为一个测试内部哨兵引入公共命名面是过度设计。
  if (!process.argv.includes("--selftest-child")) {
    const selfScript = fileURLToPath(import.meta.url);
    const spawned = spawnSync(process.execPath, [selfScript, "--selftest", "--selftest-child"], {
      encoding: "utf8",
      cwd: REPO_ROOT,
    });
    cases.push({
      name: "S16 直接调用必产生输出（非静默 exit 0）",
      ok: spawned.status === 0 && spawned.stdout.trim().length > 0,
      actual: { status: spawned.status, stdoutLen: spawned.stdout.trim().length },
      expected: { status: 0, stdoutLen: ">0" },
    });
  }

  const failed = cases.filter((c) => !c.ok);
  for (const c of cases) {
    const mark = c.ok ? "PASS" : "FAIL";
    console.log(`[${mark}] ${c.name}`);
    if (!c.ok) console.log(`       期望 ${JSON.stringify(c.expected)} 实际 ${JSON.stringify(c.actual)}`);
  }
  console.log(
    failed.length === 0
      ? `\ncheck-actions-policy selftest: ${cases.length} 例全部通过`
      : `\ncheck-actions-policy selftest: ${failed.length}/${cases.length} 例失败`,
  );
  return failed.length === 0 ? 0 : 1;
}

// ---------------------------------------------------------------- main

function main(argv) {
  if (argv.includes("--selftest")) return selftest();
  const asJson = argv.includes("--json");

  const workflowTexts = new Map();
  for (const wf of GUARDED_WORKFLOWS) {
    const abs = path.join(REPO_ROOT, wf);
    if (fs.existsSync(abs)) workflowTexts.set(wf, fs.readFileSync(abs, "utf8"));
  }

  let result;
  let policies;
  // 只有**策略列表读取**失败才做「凭据无 admin」分类：`GET /actions/policies` 是管理员级端点，
  // CI 的 GITHUB_TOKEN 读不到（403/404），把它判成永久红会让红门被无视，比不设门更糟。
  // 分类只在这一处：详情读取（`/actions/policies/{id}`）的 404 更可能是「策略在列表与详情之间
  // 被删」或形状意外，按权限放过会把真实失败伪装成「跳过」。所以详情及后续一律 fail-closed。
  try {
    policies = loadPolicies();
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    if (/ENOENT/.test(message)) {
      policies = null;
      result = {
        status: "skipped",
        findings: [],
        notes: ["未找到 gh CLI ⇒ 无法读取仓库 Actions 策略，跳过（本机无 gh 时不做判定）"],
      };
    } else if (/\b(403|404)\b/.test(message) || /admin/i.test(message)) {
      policies = null;
      result = {
        status: "unauthorized",
        findings: [],
        notes: [
          "当前凭据无 admin 权限读仓库 Actions 策略（该端点为管理员级）⇒ 跳过全量判定。" +
            "此门禁的全量形态须在有 admin 的本地/推送前执行：node scripts/check-actions-policy.mjs",
        ],
      };
    } else {
      policies = null;
      result = {
        status: "undecidable",
        findings: [`读取仓库 Actions 策略列表失败（fail-closed，不猜）：${message}`],
        notes: [],
      };
    }
  }
  if (policies !== null) {
    try {
      result = evaluate(policies, workflowTexts);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      result = {
        status: "undecidable",
        findings: [`读取策略详情/判定失败（fail-closed，不猜）：${message}`],
        notes: [],
      };
    }
  }

  if (asJson) {
    console.log(
      JSON.stringify({
        schema: "pony.actions-policy-check/1",
        status: result.status,
        findings: result.findings,
        notes: result.notes,
      }),
    );
  } else {
    for (const note of result.notes) console.log(`check-actions-policy: ${note}`);
    for (const finding of result.findings) console.error(`::error::${finding}`);
    if (result.status === "ok") console.log("check-actions-policy: 通过（触发声明与事件白名单一致）");
  }

  if (result.status === "ok" || result.status === "skipped" || result.status === "unauthorized") {
    return 0;
  }
  return result.status === "violation" ? 1 : 2;
}

// 入口守卫必须**按路径比较**，不能比 `import.meta.url` 与 `file://${path.resolve(...)}` 字符串：
// 前者是百分号编码的 URL（空格→%20、CJK→%E4…、Windows→file:///C:/…），后者是原始路径拼接的
// 伪 URL，两者在含空格/中文/Windows/软链接路径下永不相等 ⇒ main() 从不执行、脚本静默 exit 0。
// 本门禁的全量判定只存在本地（CI 只跑 selftest），静默 exit 0 等于门禁不存在——正是本文件头部
// 明令禁止的「静默跳过」。仓内正确写法见 scripts/backlog.mjs / scripts/check-secrets.mjs。
function isDirectInvocation() {
  if (!process.argv[1]) return false;
  try {
    // realpath 两侧：软链接路径调用时 argv[1] 是链接路径、import.meta.url 是真实路径。
    return (
      fs.realpathSync(path.resolve(process.argv[1])) ===
      fs.realpathSync(fileURLToPath(import.meta.url))
    );
  } catch {
    // realpath 失败（文件被删/权限）⇒ 退回纯路径比较，仍然按路径而非 URL 字符串。
    return path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
  }
}

if (isDirectInvocation()) {
  process.exit(main(process.argv.slice(2)));
}

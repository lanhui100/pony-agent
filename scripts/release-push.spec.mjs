#!/usr/bin/env node
// 负样本 + 正样本自检：release.mjs --push 必须零失败副作用、支持 Squash Merge 后基于 origin/main
// 精准定位版本提交打 tag，且兼容已有合法本地 tag；同时拦截未合入的 PR、未合入/版本错配的本地 tag、
// 远端同名 tag 指向冲突、push 失败零残留及局部 --target 误用。
// 缺陷源：B1795338249961（2026-11-22 实测 --push 先 bump，校验失败后需手工 reset + tag -d）。
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const scriptPath = path.join(__dirname, "release.mjs");
const TAG = "v9.9.9";

let failures = 0;
function check(name, cond, detail = "") {
  if (cond) {
    console.log(`  ✓ ${name}`);
  } else {
    failures++;
    console.error(`  ✗ ${name}${detail ? `\n      ${detail.replace(/\n/g, "\n      ")}` : ""}`);
  }
}

const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "pony-release-push-spec-")));
const home = path.join(root, "home");
const origin = path.join(root, "origin.git");
const work = path.join(root, "work");
fs.mkdirSync(home, { recursive: true });

const env = {
  ...process.env,
  HOME: home,
  XDG_CONFIG_HOME: path.join(home, ".config"),
  GIT_CONFIG_NOSYSTEM: "1",
  GIT_AUTHOR_NAME: "spec",
  GIT_AUTHOR_EMAIL: "spec@example.com",
  GIT_COMMITTER_NAME: "spec",
  GIT_COMMITTER_EMAIL: "spec@example.com",
  GIT_TERMINAL_PROMPT: "0",
  PONY_RELEASE_REPO_ROOT: work
};

function sh(cmd, cwd = root) {
  const r = spawnSync("bash", ["-c", cmd], { cwd, encoding: "utf8", env });
  return { code: r.status, out: `${r.stdout || ""}${r.stderr || ""}` };
}

function must(cmd, cwd = root) {
  const r = sh(cmd, cwd);
  if (r.code !== 0) throw new Error(`命令失败(${r.code}): ${cmd}\n${r.out}`);
  return r.out.trim();
}

function snapshot() {
  return {
    head: must("git rev-parse HEAD", work),
    tags: must("git tag --list", work),
    status: must("git status --porcelain", work),
    remoteTags: must("git ls-remote --tags origin", work)
  };
}

function writeVersion(verStr, dir = work) {
  const [major, minor, patch] = verStr.split(".").map(Number);
  fs.writeFileSync(
    path.join(dir, ".version.json"),
    `${JSON.stringify({ core: { major: 0, minor: 1, patch: 1 }, tauri: { major, minor, patch }, history: [], lastBump: new Date().toISOString() }, null, 2)}\n`
  );
  fs.writeFileSync(
    path.join(dir, "package.json"),
    `${JSON.stringify({ name: "pony-agent", version: verStr }, null, 2)}\n`
  );
}

function runPush() {
  return sh(`node "${scriptPath}" --push`, work);
}

try {
  must(`git init --bare -b main "${origin}"`);
  must(`git clone "${origin}" "${work}"`);
  writeVersion("9.9.8", work);
  fs.writeFileSync(path.join(work, "README.md"), "sandbox\n");
  must("git add -A && git commit -m init", work);
  must("git push -u origin main", work);

  // P1：本地无 tag 且 origin/main 尚未合入目标版本（9.9.9 仅在本地）=> 拒绝，零本地副作用
  writeVersion("9.9.9", work);
  must("git add -A && git commit -m 'chore(release): bump version to 9.9.9'", work);
  const before1 = snapshot();
  const r1 = runPush();
  const after1 = snapshot();
  check("P1 未合入 origin/main 时 exit 1", r1.code === 1, `exit=${r1.code}\n${r1.out}`);
  check("P1 报错指明 origin/main 尚未包含目标版本", r1.out.includes("尚未包含目标版本 9.9.9"), r1.out);
  check("P1 不产生 commit", after1.head === before1.head, `${before1.head} -> ${after1.head}`);
  check("P1 不产生 tag", after1.tags === before1.tags, `tags: [${after1.tags}]`);
  check("P1 不污染工作区", after1.status === before1.status, `status: [${after1.status}]`);
  check("P1 远端无 tag", after1.remoteTags === "", `remote: [${after1.remoteTags}]`);

  // P2：本地已有 tag，但指向尚未进入 origin/main 的提交 => 拒绝，且远端无该 tag
  const localOnly = must("git rev-parse HEAD", work);
  must(`git tag ${TAG}`, work);
  const before2 = snapshot();
  const r2 = runPush();
  const after2 = snapshot();
  check("P2 本地 tag 未合入 main 时 exit 1", r2.code === 1, `exit=${r2.code}\n${r2.out}`);
  check("P2 报错指明尚未进入 origin/main", r2.out.includes("尚未进入 origin/main"), r2.out);
  check("P2 提示无需清理", r2.out.includes("无需清理"), r2.out);
  check("P2 HEAD 不变", after2.head === before2.head && after2.head === localOnly, `${before2.head} -> ${after2.head}`);
  check("P2 未新增 tag", after2.tags === before2.tags, `tags: [${after2.tags}]`);
  check("P2 远端仍无 tag", after2.remoteTags === "", `remote: [${after2.remoteTags}]`);

  // 清理本地未合入 tag，并模拟 PR 通过 Squash Merge 合入 origin/main
  must(`git tag -d ${TAG}`, work);
  must("git push origin main", work);

  // P3：Squash 合并后（本地无 tag，origin/main 已是 9.9.9）=> 自动基于 origin/main 推 tag 并同步本地 tag
  const before3 = snapshot();
  const r3 = runPush();
  const after3 = snapshot();
  check("P3 Squash 合入 main 后 exit 0", r3.code === 0, `exit=${r3.code}\n${r3.out}`);
  check("P3 远端出现该 tag", after3.remoteTags.includes(`refs/tags/${TAG}`), `remote: [${after3.remoteTags}]`);
  check(
    "P3 同步创建本地 tag 且精确指向 origin/main",
    after3.tags.includes(TAG) && must(`git rev-parse ${TAG}`, work) === must("git rev-parse origin/main", work),
    `tags: [${after3.tags}]`
  );
  check("P3 不改 HEAD / 不污染工作区", after3.head === before3.head && after3.status === before3.status);

  // P4：幂等重跑 => exit 0 且提示幂等跳过
  const r4 = runPush();
  check("P4 重跑 exit 0", r4.code === 0, `exit=${r4.code}\n${r4.out}`);
  check("P4 提示幂等跳过", r4.out.includes("幂等跳过"), r4.out);

  // P5：远端已存在同名 tag 但指向不同提交 => 拒绝覆盖
  must("git commit --allow-empty -m second && git push origin main", work);
  must(`git tag -f ${TAG}`, work);
  const r5 = runPush();
  check("P5 远端指向不一致时 exit 1", r5.code === 1, `exit=${r5.code}\n${r5.out}`);
  check("P5 报错指明远端已存在且指向不同", r5.out.includes(`远端 tag ${TAG} 已存在`) && r5.out.includes("目标指向"), r5.out);
  check(
    "P5 不覆盖远端 tag",
    must(`git ls-remote origin refs/tags/${TAG}`, work).split(/\s+/)[0] !== must(`git rev-parse ${TAG}`, work)
  );

  // P6：局部 --target 守卫 => 拒绝 --target core 与 --target tauri
  const r6a = sh(`node "${scriptPath}" --target core`, work);
  const r6b = sh(`node "${scriptPath}" --target tauri`, work);
  check("P6a --target core 被 fail-closed 拒绝", r6a.code === 1 && r6a.out.includes("禁止局部 --target core"), r6a.out);
  check("P6b --target tauri 被 fail-closed 拒绝", r6b.code === 1 && r6b.out.includes("禁止局部 --target tauri"), r6b.out);

  // P7：发版 PR 合并后 main 又合入新提交 => tag 精准落在 bump 提交上，不静默卷入后续 PR
  writeVersion("10.0.0", work);
  must("git add -A && git commit -m 'chore(release): bump version to 10.0.0'", work);
  const bumpSha10 = must("git rev-parse HEAD", work);
  fs.writeFileSync(path.join(work, "README.md"), "post-bump feature\n");
  must("git add -A && git commit -m 'feat(core): landed after release PR'", work);
  must("git push origin main", work);
  const r7 = runPush();
  check("P7 后续提交到达后仍 exit 0", r7.code === 0, `exit=${r7.code}\n${r7.out}`);
  check("P7 提示精准指向版本提交", r7.out.includes("避免静默卷入后续 PR"), r7.out);
  check(
    "P7 远端与本地 v10.0.0 均指向 bump 提交而非最新 main",
    must("git rev-parse v10.0.0", work) === bumpSha10 &&
      must("git ls-remote origin refs/tags/v10.0.0", work).split(/\s+/)[0] === bumpSha10
  );

  // P8：origin 不可达（fetch 失败）=> fail-closed 且零本地 tag 残留
  writeVersion("10.0.1", work);
  must("git add -A && git commit -m 'chore(release): bump version to 10.0.1'", work);
  must("git remote set-url origin /nonexistent/pony-origin.git", work);
  const before8Tags = must("git tag --list", work);
  const r8 = runPush();
  const after8Tags = must("git tag --list", work);
  check("P8 origin 不可达时 exit 1", r8.code === 1, `exit=${r8.code}\n${r8.out}`);
  check("P8 报错指明 fetch 失败", r8.out.includes("git fetch origin main 失败"), r8.out);
  check("P8 失败不残留本地 tag", after8Tags === before8Tags, `tags: [${after8Tags}]`);
} catch (err) {
  failures++;
  console.error(`  ✗ 自检异常终止：${err.message}`);
} finally {
  try {
    fs.rmSync(root, { recursive: true, force: true });
  } catch {
    // 清理失败不影响结论
  }
}

if (failures > 0) {
  console.error(`\nrelease-push 自检失败：${failures} 项`);
  process.exit(1);
}
console.log("\nrelease-push 自检通过。");

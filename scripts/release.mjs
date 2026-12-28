import fs from "node:fs";
import path from "node:path";
import { execSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
// PONY_RELEASE_REPO_ROOT 仅作自检沙箱注入点（scripts/release-push.spec.mjs），生产调用不设置。
const repoRoot = process.env.PONY_RELEASE_REPO_ROOT
  ? path.resolve(process.env.PONY_RELEASE_REPO_ROOT)
  : path.resolve(__dirname, "..");
const versionFile = path.join(repoRoot, ".version.json");
const coreCargoFiles = [
  "crates/pony-agent-core/Cargo.toml",
  "crates/pony-tui/Cargo.toml",
  "crates/pony-cli/Cargo.toml",
  "crates/pony-protocol/Cargo.toml",
  "crates/pony-observability/Cargo.toml",
  "crates/pony-provider/Cargo.toml",
  "crates/pony-storage/Cargo.toml",
  "crates/pony-tools/Cargo.toml",
  "crates/pony-acp/Cargo.toml",
  "crates/pony-workflow/Cargo.toml",
  "crates/pony-http/Cargo.toml",
];
const tauriCargo = path.join(repoRoot, "src-tauri/Cargo.toml");
const packageJson = path.join(repoRoot, "package.json");
const tauriConf = path.join(repoRoot, "src-tauri/tauri.conf.json");

function getVersionString(major, minor, patch) {
  return `${major}.${minor}.${patch}`;
}

const args = process.argv.slice(2);
let target = "all";
let segment = "patch";
let pushAfter = false;
let dryRun = false;
let showOnly = false;

for (let i = 0; i < args.length; i++) {
  if (args[i] === "--target" && args[i + 1]) target = args[++i];
  if (args[i] === "--segment" && args[i + 1]) segment = args[++i];
  if (args[i] === "--push") pushAfter = true;
  if (args[i] === "--dry-run") dryRun = true;
  if (args[i] === "--show") showOnly = true;
}

if (!fs.existsSync(versionFile)) {
  console.error(".version.json not found!");
  process.exit(1);
}

const state = JSON.parse(fs.readFileSync(versionFile, "utf8"));

function runGit(gitArgs, { allowFail = false } = {}) {
  try {
    const out = execSync(`git ${gitArgs}`, {
      cwd: repoRoot,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, GIT_TERMINAL_PROMPT: "0" }
    });
    return out.trim();
  } catch (err) {
    if (allowFail) return null;
    throw err;
  }
}

function failPush(lines) {
  console.error("");
  for (const line of lines) console.error(line);
  console.error("");
  process.exit(1);
}

function readGitJson(ref, relPath) {
  const raw = runGit(`show ${ref}:${relPath}`, { allowFail: true });
  if (!raw) return null;
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

// B1795338249961（2026-11-22 v0.1.203 发版实测）+ Squash-first 发版加固：
// --push 绝不改写 HEAD 或提交；支持两种合规路径：
//   1. 推荐路径（Squash Merge 后打 tag）：本地尚未打 tag 时，校验 origin/main 已合入目标版本，
//      精准定位在 origin/main 上写入该版本的提交（避免静默卷入发版 PR 后新合入的提交），
//      直接推送 <bumpSha> -> refs/tags/vX.Y.Z，推送成功后再同步创建本地 tag（任意失败均零本地副作用）。
//   2. 兼容路径（本地已有 tag）：校验该 tag 已在 origin/main 历史上且版本一致，再推送该 tag。
function pushTagOnly() {
  const targetVer = getVersionString(state.tauri.major, state.tauri.minor, state.tauri.patch);
  const tagName = `v${targetVer}`;
  console.log(`[release:push] 目标 tag: ${tagName}（取自 .version.json 的 tauri 版本）`);

  if (runGit("status --porcelain", { allowFail: true })) {
    console.warn("[release:push] WARN: 工作区有未提交改动；tag 只指向已合入 origin/main 的提交，这些改动不会进入本次发布。");
  }

  const fetchOut = runGit("fetch origin main --quiet", { allowFail: true });
  if (fetchOut === null) {
    failPush([
      "[release:push] 拒绝执行：git fetch origin main 失败，无法确认远端主干最新状态。",
      "  请检查网络或仓库权限后重跑；本地未做任何改动，无需清理。"
    ]);
  }
  const originMainSha = runGit("rev-parse --verify --quiet origin/main^{commit}", { allowFail: true });
  if (!originMainSha) {
    failPush([
      "[release:push] 拒绝执行：读不到 origin/main，无法校验发版提交是否已合入主干。",
      "  网络/权限修好后重跑；本地未做任何改动。",
      "  手工核对：git fetch origin main && git rev-parse origin/main"
    ]);
  }

  const localTagCommit = runGit(`rev-parse --verify --quiet ${tagName}^{commit}`, { allowFail: true });
  let targetSha;

  if (localTagCommit) {
    if (runGit(`merge-base --is-ancestor ${localTagCommit} origin/main`, { allowFail: true }) === null) {
      failPush([
        `[release:push] 拒绝推送 tag：本地 ${tagName} (${localTagCommit.slice(0, 7)}) 指向的提交尚未进入 origin/main。`,
        "  若发版 PR 已使用 Squash Merge 合并，请先删除旧本地 tag 再重跑：",
        `    git tag -d ${tagName} && npm run release:push`,
        "  若发版 PR 尚未合并，请先合并 PR 再重跑。",
        "  本地未做任何改动（无新 commit、无新 tag），无需清理。"
      ]);
    }
    const tagState = readGitJson(localTagCommit, ".version.json");
    const tagTauriVer = tagState?.tauri
      ? getVersionString(tagState.tauri.major, tagState.tauri.minor, tagState.tauri.patch)
      : null;
    if (tagTauriVer !== targetVer) {
      failPush([
        `[release:push] 拒绝推送 tag：本地 ${tagName} (${localTagCommit.slice(0, 7)}) 的 .version.json 版本为 ${tagTauriVer ?? "<缺失>"}，与目标版本 ${targetVer} 不一致。`,
        "  本地未做任何改动，无需清理。"
      ]);
    }
    targetSha = localTagCommit;
  } else {
    const remoteState = readGitJson("origin/main", ".version.json");
    if (!remoteState || !remoteState.tauri) {
      failPush([
        "[release:push] 拒绝执行：无法从 origin/main 读取 .version.json。",
        "  本地未做任何改动，无需清理。"
      ]);
    }
    const remoteTauriVer = getVersionString(
      remoteState.tauri.major,
      remoteState.tauri.minor,
      remoteState.tauri.patch
    );
    if (remoteTauriVer !== targetVer) {
      failPush([
        `[release:push] 拒绝推送 tag：origin/main 当前版本为 ${remoteTauriVer}，尚未包含目标版本 ${targetVer}。`,
        "  main 受保护（禁止直推），请先把发版 PR（支持 Squash Merge）合并进 main 后再执行：",
        "    1. git switch -c chore/release-v<version> origin/main",
        "    2. npm run release                              # 本地 bump + commit（不提前打 tag）",
        "    3. git push -u origin <branch> && gh pr create",
        "    4. CI 全绿后 Squash and merge 合并进 main",
        "    5. npm run release:push                         # 基于 origin/main 打 tag 并触发发布",
        "  本地未做任何改动（无新 commit、无新 tag），无需清理。"
      ]);
    }

    // 精准定位 origin/main 上最后一次修改 .version.json 的提交（即发版 PR 合并提交），
    // 防止发版 PR 合并后又有新 PR 合入 main 时被静默卷入本次发布。
    const bumpSha = runGit("log -n 1 --format=%H origin/main -- .version.json", { allowFail: true }) || originMainSha;
    const bumpState = readGitJson(bumpSha, ".version.json");
    const bumpTauriVer = bumpState?.tauri
      ? getVersionString(bumpState.tauri.major, bumpState.tauri.minor, bumpState.tauri.patch)
      : null;
    if (bumpTauriVer !== targetVer) {
      failPush([
        `[release:push] 拒绝推送 tag：定位到的版本提交 ${bumpSha.slice(0, 7)} 版本为 ${bumpTauriVer ?? "<缺失>"}，与目标版本 ${targetVer} 不一致。`,
        "  本地未做任何改动，无需清理。"
      ]);
    }
    const bumpPkg = readGitJson(bumpSha, "package.json");
    if (!bumpPkg || !bumpPkg.version || bumpPkg.version !== targetVer) {
      failPush([
        `[release:push] 拒绝推送 tag：提交 ${bumpSha.slice(0, 7)} 上 package.json (${bumpPkg?.version ?? "<缺失>"}) 与 .version.json (${targetVer}) 不一致。`,
        "  本地未做任何改动，无需清理。"
      ]);
    }
    if (bumpSha !== originMainSha) {
      console.log(
        `[release:push] 检测到 origin/main (${originMainSha.slice(0, 7)}) 在版本提交 ${bumpSha.slice(0, 7)} 之后已有新提交；` +
        `tag 将精准指向版本提交 ${bumpSha.slice(0, 7)}，避免静默卷入后续 PR。`
      );
    }
    targetSha = bumpSha;
  }

  const remoteRaw = runGit(`ls-remote --tags origin "refs/tags/${tagName}" "refs/tags/${tagName}^{}"`, { allowFail: true });
  if (remoteRaw === null) {
    failPush([
      `[release:push] 拒绝执行：git ls-remote 查询远端 tag ${tagName} 失败，无法确认是否存在同名 tag 冲突。`,
      "  请检查网络或仓库权限后重跑；本地未做任何改动，无需清理。"
    ]);
  }
  const remoteLines = remoteRaw.split("\n").filter(Boolean);
  if (remoteLines.length > 0) {
    const remoteSha = (remoteLines.find((l) => l.endsWith("^{}")) || remoteLines[0]).split(/\s+/)[0];
    if (remoteSha === targetSha) {
      console.log(`[release:push] tag ${tagName} 已在远端且指向 ${targetSha.slice(0, 7)}，幂等跳过（本地无改动）。`);
      return;
    }
    failPush([
      `[release:push] 拒绝推送：远端 tag ${tagName} 已存在，但指向 ${remoteSha.slice(0, 7)}；目标指向 ${targetSha.slice(0, 7)}。`,
      "  同名 tag 重指会覆盖发布历史，需人工确认，脚本不代劳：",
      `    确认目标为准：git push --force origin ${targetSha}:refs/tags/${tagName}   # 慎用`,
      `    确认远端为准：git tag -d ${tagName} 2>/dev/null; git fetch origin tag ${tagName}`
    ]);
  }

  console.log(`[release:push] 推送 tag ${tagName} (${targetSha.slice(0, 7)}) -> origin（只推 tag，不推分支）`);
  try {
    execSync(`git push origin ${targetSha}:refs/tags/${tagName}`, {
      stdio: "inherit",
      cwd: repoRoot,
      env: { ...process.env, GIT_TERMINAL_PROMPT: "0" }
    });
  } catch {
    failPush([
      `[release:push] git push 失败：tag ${tagName} 未推送。`,
      "  本地未做任何改动，排除网络/权限问题后重跑本命令即可。"
    ]);
  }

  if (!localTagCommit) {
    runGit(`tag ${tagName} ${targetSha}`, { allowFail: true });
  }
  console.log(`[release:push] tag ${tagName} 已推送（指向 ${targetSha.slice(0, 7)}），release workflow 将从该 tag 构建。`);
}

if (showOnly) {
  console.log(`core: ${getVersionString(state.core.major, state.core.minor, state.core.patch)}`);
  console.log(`tauri: ${getVersionString(state.tauri.major, state.tauri.minor, state.tauri.patch)}`);
  process.exit(0);
}

if (pushAfter) {
  pushTagOnly();
  process.exit(0);
}

if (target !== "all") {
  failPush([
    `[release] 拒绝执行：当前发布契约禁止局部 --target ${target}（仅允许 --target all）。`,
    "  原因：release.yml 的 preflight 同时要求 tag (v<tauri>) 递增与 CLI 清单 (core) 严格递增（ADR 0097）。",
    "  单独 bump core 会撞已存在 tag，单独 bump tauri 会在 CI preflight 硬失败。",
    "  请直接使用 `npm run release`（默认同时递增 core 与 tauri）。"
  ]);
}

const now = new Date().toISOString();
const bumpTargets = ["core", "tauri"];
const bumpLog = [];

for (const comp of bumpTargets) {
  const ver = state[comp];
  const from = getVersionString(ver.major, ver.minor, ver.patch);
  if (segment === "major") {
    ver.major++;
    ver.minor = 0;
    ver.patch = 0;
  } else if (segment === "minor") {
    ver.minor++;
    ver.patch = 0;
  } else {
    ver.patch++;
  }
  const to = getVersionString(ver.major, ver.minor, ver.patch);
  bumpLog.push({ component: comp, from, to, segment });
}

if (dryRun) {
  console.log("[release] DRY RUN — no files were written:");
  for (const b of bumpLog) {
    console.log(`  - ${b.component}: ${b.from} -> ${b.to} (${b.segment})`);
  }
  process.exit(0);
}

// 写盘前快照所有待修改版本文件，若后续 cargo metadata 或 version:check 失败则精准回滚，不伤及其他未提交改动。
const filesToSnapshot = [
  versionFile,
  tauriCargo,
  packageJson,
  tauriConf,
  path.join(repoRoot, "Cargo.lock"),
  ...coreCargoFiles.map((rel) => path.join(repoRoot, rel)),
];
const originalSnapshots = new Map();
for (const filePath of filesToSnapshot) {
  if (fs.existsSync(filePath)) {
    originalSnapshots.set(filePath, fs.readFileSync(filePath, "utf8"));
  }
}

function rollbackVersionFiles() {
  for (const [filePath, content] of originalSnapshots.entries()) {
    try {
      fs.writeFileSync(filePath, content);
    } catch {
      // 尽量恢复其余文件
    }
  }
}

state.lastBump = now;
state.history.push({
  commit: "",
  timestamp: now,
  bumps: bumpLog.map(b => ({
    from: b.from,
    to: b.to,
    component: b.component,
    segment: b.segment
  }))
});
fs.writeFileSync(versionFile, JSON.stringify(state, null, 2) + "\n");

function updateCargoVersion(filePath, verStr) {
  if (!fs.existsSync(filePath)) return;
  let content = fs.readFileSync(filePath, "utf8");
  content = content.replace(/^version\s*=\s*"[0-9.]+"/m, `version = "${verStr}"`);
  fs.writeFileSync(filePath, content);
}

if (bumpTargets.includes("core")) {
  const coreVerStr = getVersionString(state.core.major, state.core.minor, state.core.patch);
  for (const rel of coreCargoFiles) {
    updateCargoVersion(path.join(repoRoot, rel), coreVerStr);
  }
}

if (bumpTargets.includes("tauri")) {
  const tauriVerStr = getVersionString(state.tauri.major, state.tauri.minor, state.tauri.patch);
  updateCargoVersion(tauriCargo, tauriVerStr);

  const pkg = JSON.parse(fs.readFileSync(packageJson, "utf8"));
  pkg.version = tauriVerStr;
  fs.writeFileSync(packageJson, JSON.stringify(pkg, null, 2) + "\n");

  const conf = JSON.parse(fs.readFileSync(tauriConf, "utf8"));
  conf.version = tauriVerStr;
  fs.writeFileSync(tauriConf, JSON.stringify(conf, null, 2) + "\n");
}

console.log("[bump-version] Version bumped successfully:");
for (const b of bumpLog) {
  console.log(`  - ${b.component}: ${b.from} -> ${b.to} (${b.segment})`);
}

// ADR 0011: 同步 Cargo.lock 中的 workspace 本地成员版本（fail-closed：不同步会导致 release --locked 必败）。
try {
  execSync("cargo metadata --format-version 1", { stdio: ["ignore", "ignore", "pipe"], cwd: repoRoot });
  console.log("[bump-version] Synced Cargo.lock (workspace member versions)");
} catch (err) {
  rollbackVersionFiles();
  const stderrTail = (err && err.stderr ? String(err.stderr) : "").trim().split("\n").slice(-5).join("\n");
  failPush([
    `[bump-version] ERROR: cargo metadata failed: ${err.message}`,
    ...(stderrTail ? [`  cargo stderr:\n  ${stderrTail.replace(/\n/g, "\n  ")}`] : []),
    "  Cargo.lock 未同步会导致 CI release (--locked) 构建必败，已自动回滚本次修改的版本文件（零副作用）。",
    "  请检查 cargo 工具链后重试。"
  ]);
}

// Check and verify version sync
try {
  execSync("node scripts/check-version-sync.mjs", { stdio: "inherit", cwd: repoRoot });
} catch {
  rollbackVersionFiles();
  failPush([
    "[bump-version] ERROR: check-version-sync 校验未通过，已自动回滚本次修改的版本文件。"
  ]);
}

const tauriVer = getVersionString(state.tauri.major, state.tauri.minor, state.tauri.patch);
const tagName = `v${tauriVer}`;

// Commit only (ADR 0011: git add 包含 Cargo.lock；不再提前打本地 tag，支持发版 PR 统一使用 Squash Merge)
execSync("git add package.json src-tauri/Cargo.toml src-tauri/tauri.conf.json .version.json Cargo.lock", { stdio: "inherit", cwd: repoRoot });
if (bumpTargets.includes("core")) {
  execSync(`git add ${coreCargoFiles.join(" ")}`, { stdio: "inherit", cwd: repoRoot });
}

execSync(`git commit -m "chore(release): bump version to ${tauriVer}"`, { stdio: "inherit", cwd: repoRoot });
console.log(`[bump-version] Created release bump commit for ${tagName} (tag will be created after PR merge)`);

console.log(
  `[bump-version] NOTE: 已生成版本提交（未提前打本地 tag）。请将发版 PR 以 Squash Merge 合并进 main 后，再执行 'npm run release:push' 基于 origin/main 打 tag 并触发发布。`
);

#!/usr/bin/env node
/**
 * CLI 发布平台矩阵的唯一真值源。
 *
 * 为什么需要这个文件（2026-11-09，ADR 0108）：
 *   客户端 `crates/pony-agent-core/src/agent/updater.rs::current_platform()` 认识 5 个平台标识，
 *   而 `.github/workflows/release.yml` 历史上只产出 `linux-x86_64` 一个资产 —— 「承诺了但不发」
 *   在 macOS / ARM 机器上表现为 `pony update` 稳定报 UnsupportedPlatform，且没有任何门禁能发现。
 *   本文件把「发布哪些平台、在哪个 runner 上发、哪个平台必须成功」收成一处，由
 *   `scripts/check-cli-release-contract.mjs` 与 workflow + 客户端词表做三方对齐校验。
 *
 * 术语冻结（ADR 0108 决定 4）：
 *   - 「CLI 制品」指 `pony`（TUI 入口）二进制，资产名 `pony-tui_<ver>_<platform>`；
 *     Windows（`windows-x86_64`）产物为 `.exe`，资产名追加 `.exe` 后缀（自更新仍留 P4）；
 *   - 清单资产名 `pony-cli-latest.json` 里的 `cli` 指**命令行形态**（`pony <子命令>`），不是独立二进制；
 *   - 本仓只产出单二进制 `pony`（无头子命令由 `pony-cli` 库提供，不产出独立公开制品）。
 */

/** 清单资产名：已烧进存量二进制，改名 = 老客户端永远发现不到更新。 */
export const CLI_MANIFEST_ASSET = "pony-cli-latest.json";

/** 清单 schema 字面量（客户端 `parse_cli_manifest` 硬校验）。 */
export const CLI_MANIFEST_SCHEMA = "pony-cli-manifest";

/** 制品资产名前缀。 */
export const CLI_ASSET_PREFIX = "pony-tui";

/**
 * 发布清单 `surface` 字段真值源（区分运行端，与运行时 `ClientSurface` 词表对齐）：
 *   - CLI 清单 `pony-cli-latest.json` ⇒ `cli`；
 *   - 桌面端 Tauri updater 清单 `latest.json` ⇒ `desktop`（由 release.yml 写入，门禁校验对齐）。
 * 老清单可能缺该字段，消费侧按「缺失 = 历史兼容放行，出现则必须等于本端真值」处理。
 */
export const CLI_MANIFEST_SURFACE = "cli";
export const DESKTOP_MANIFEST_SURFACE = "desktop";

/**
 * 本轮发布必须成功的平台（双必需）：linux-x86_64 + windows-x86_64。
 * 缺失即 publish 失败，不允许「发布成功但一个 CLI 制品都没有」或只带边缘平台。
 */
export const REQUIRED_PLATFORMS = ["linux-x86_64", "windows-x86_64"];

/**
 * 发布矩阵。`required: false` 的平台走 `continue-on-error`：编译不过时本轮该平台的资产缺席，
 * 客户端明确报 UnsupportedPlatform（错误串会列出清单已有平台），而不是把整次发版拖红。
 *
 * `runner` 用原生 runner 而非交叉编译：native-tls / keyring / dbus 的 C 依赖在交叉目标上
 * 需要成体系 sysroot，失败率高；原生 runner 同时更接近用户机器。
 */
export const CLI_PLATFORMS = [
  {
    id: "linux-x86_64",
    runner: "ubuntu-latest",
    required: true,
    linuxDeps: true,
  },
  {
    id: "linux-aarch64",
    runner: "ubuntu-24.04-arm",
    required: false,
    linuxDeps: true,
  },
  {
    id: "windows-x86_64",
    runner: "windows-latest",
    required: true,
    linuxDeps: false,
    assetExtension: ".exe",
  },
];

/**
 * 客户端词表里存在、但**刻意不发布**的平台，附结构性理由。
 * 门禁要求「不发布集合 ∩ 发布集合 = ∅」。
 */
export const NOT_PUBLISHED_PLATFORMS = [
  {
    id: "macos-x86_64",
    reason: "GitHub 已无 Intel macOS runner 稳定供给，存量 Intel Mac 趋零；用户从源码构建",
  },
  {
    id: "macos-aarch64",
    reason:
      "2026-12-02 暂停：GitHub hosted macOS runner 容量不可得，发版与 CI 连续 cancelled" +
      "（annotation「job was not acquired by Runner of type hosted」），出不了制品只会拖红发版；" +
      "恢复条件：macos-latest 稳定供给后，从本表移除并同批加回 release.yml 矩阵（ADR 2026-12-02）",
  },
];

export const PUBLISHED_PLATFORM_IDS = CLI_PLATFORMS.map((entry) => entry.id);

/** 制品资产名：`pony-tui_<core 版本>_<平台标识>`；Windows 追加 `.exe`。 */
export function assetNameFor(platformId, version) {
  const platform = CLI_PLATFORMS.find((entry) => entry.id === platformId);
  const extension = platform?.assetExtension ?? "";
  return `${CLI_ASSET_PREFIX}_${version}_${platformId}${extension}`;
}

/** 从资产名反解平台标识；不合名的返回 null（fail-closed，不做宽容解析）。 */
export function platformFromAssetName(assetName, version) {
  if (typeof assetName !== "string") return null;
  return PUBLISHED_PLATFORM_IDS.find((id) => assetName === assetNameFor(id, version)) ?? null;
}

/** 解析 release.yml 里 `matrix.include` 声明的 platform 标识集合。 */
export function parseWorkflowPlatformIds(workflowText) {
  const ids = [];
  for (const match of workflowText.matchAll(/^\s*-\s*platform:\s*([A-Za-z0-9_-]+)\s*$/gm)) {
    ids.push(match[1]);
  }
  return ids;
}

/** 解析 release.yml 里每个 `- platform:` 矩阵条目的 runner / required / linux_deps。 */
export function parseWorkflowMatrix(workflowText) {
  const lines = String(workflowText ?? "").split(/\r?\n/);
  const entries = [];
  for (let index = 0; index < lines.length; index += 1) {
    const head = /^(\s*)-\s*platform:\s*([A-Za-z0-9_-]+)\s*$/.exec(lines[index]);
    if (!head) continue;
    const dashIndent = head[1].length;
    const entry = { id: head[2], runner: "", required: false, linuxDeps: false };
    for (let cursor = index + 1; cursor < lines.length; cursor += 1) {
      const line = lines[cursor];
      if (line.trim() === "") continue;
      const indent = /^(\s*)/.exec(line)[1].length;
      if (indent <= dashIndent) break;
      const runner = /^\s*runs_on:\s*(\S+)\s*$/.exec(line);
      if (runner) entry.runner = runner[1];
      const required = /^\s*required:\s*(true|false)\s*$/.exec(line);
      if (required) entry.required = required[1] === "true";
      const linuxDeps = /^\s*linux_deps:\s*(true|false)\s*$/.exec(line);
      if (linuxDeps) entry.linuxDeps = linuxDeps[1] === "true";
    }
    entries.push(entry);
  }
  return entries;
}

/** 解析 updater.rs `current_platform()` 的 match 臂，取客户端认识的标识集合。 */
export function parseClientPlatformVocabulary(sourceText) {
  const ids = new Set();
  const pattern = /\(\"([a-z]+)\",\s*\"([A-Za-z0-9_]+)\"\)\s*=>\s*Some\(\"([a-z]+-[A-Za-z0-9_]+)\"\)/g;
  for (const match of sourceText.matchAll(pattern)) {
    const [, os, arch, id] = match;
    // 只认 `os + arch => Some(id)` 且 id 必须由两者拼成的臂，避免把测试里手抄的期望表
    // 也当成语义词表（测试表与实现同文，重复计入不影响集合，但口径上只应有一处真值）。
    if (id === `${os}-${arch}`) ids.add(id);
  }
  return ids;
}

/** 解析 updater.rs 里 `CLI_MANIFEST_ASSET` 的字符串字面量（找不到返回 null）。 */
export function parseClientManifestAssetConstant(sourceText) {
  const match = /pub const CLI_MANIFEST_ASSET:\s*&str\s*=\s*\"([^\"]+)\"/.exec(sourceText);
  return match ? match[1] : null;
}

function sortedJson(values) {
  return JSON.stringify([...values].sort());
}

/**
 * 三方对齐判定（纯函数，供门禁与单测复用）。返回 `{ ok, problems }`。
 *
 * 规则：
 *  1. workflow 矩阵的平台集合必须与真值源**完全相等**（多发一个 = 静默漏上传；少发一个 = 承诺落空）；
 *  2. 真值源发布的每个平台必须在客户端词表内，否则该平台的资产没有任何客户端能选中（死制品）；
 *  3. `REQUIRED_PLATFORMS` 每个平台必须既在真值源又在 workflow；
 *  4. `NOT_PUBLISHED_PLATFORMS` 里的平台不得出现在发布集合；
 *  5. 客户端 `CLI_MANIFEST_ASSET` 字面量必须等于真值源常量（改名会让存量二进制静默断更）；
 *  6. 传入 `workflowMatrixEntries` 时，每个发布平台必须有唯一条目，且 runner / required /
 *     linux_deps 与真值源逐项一致（防止矩阵条目漂移）。
 */
export function evaluateReleaseContract({
  clientVocabulary,
  workflowPlatformIds,
  workflowMatrixEntries,
  assetConstant,
}) {
  const problems = [];
  const published = PUBLISHED_PLATFORM_IDS;
  const workflowIds =
    workflowPlatformIds ??
    (Array.isArray(workflowMatrixEntries)
      ? workflowMatrixEntries.map((entry) => entry.id)
      : undefined);
  const declaredIds = new Set([
    ...(workflowIds ?? []),
    ...(Array.isArray(workflowMatrixEntries)
      ? workflowMatrixEntries.map((entry) => entry.id)
      : []),
  ]);

  if (sortedJson(workflowIds ?? []) !== sortedJson(published)) {
    problems.push(
      `release.yml 矩阵 ${JSON.stringify([...(workflowIds ?? [])].sort())} ` +
        `与真值源 scripts/cli-platforms.mjs ${JSON.stringify([...published].sort())} 不一致`
    );
  }
  for (const id of published) {
    if (!clientVocabulary?.has(id)) {
      problems.push(
        `平台 ${id} 会发布制品，但客户端 current_platform() 不认识它 ⇒ 该资产永远不会被任何客户端选中（死制品）`
      );
    }
  }
  for (const requiredId of REQUIRED_PLATFORMS) {
    if (!published.includes(requiredId)) {
      problems.push(`必需平台 ${requiredId} 不在发布矩阵里`);
    }
    if (!workflowIds?.includes(requiredId)) {
      problems.push(`release.yml 矩阵缺少必需平台 ${requiredId}`);
    }
  }
  for (const entry of NOT_PUBLISHED_PLATFORMS) {
    if (published.includes(entry.id)) {
      problems.push(`平台 ${entry.id} 已登记为「刻意不发布」（${entry.reason}），却出现在发布矩阵`);
    }
    if (workflowIds?.includes(entry.id)) {
      problems.push(
        `release.yml 把 ${entry.id} 排进了 build 矩阵，但该平台已登记为刻意不发布：${entry.reason}`
      );
    }
  }
  const knownIds = new Set([
    ...published,
    ...NOT_PUBLISHED_PLATFORMS.map((entry) => entry.id),
  ]);
  for (const id of declaredIds) {
    if (!knownIds.has(id)) {
      problems.push(`release.yml 声明了未登记的平台 ${id}：必须同步写进 cli-platforms.mjs`);
    }
  }
  if (assetConstant !== CLI_MANIFEST_ASSET) {
    problems.push(
      `客户端清单资产名被改成 ${JSON.stringify(assetConstant)}；该常量已烧进存量二进制，` +
        `改名会让老客户端永远发现不到更新（冻结口径见 ADR 0108 决定 4）`
    );
  }
  if (Array.isArray(workflowMatrixEntries)) {
    const counts = new Map();
    for (const entry of workflowMatrixEntries) {
      counts.set(entry.id, (counts.get(entry.id) ?? 0) + 1);
    }
    for (const [id, count] of counts) {
      if (count > 1) {
        problems.push(`release.yml 矩阵中平台 ${id} 出现重复条目`);
      }
    }
    for (const platform of CLI_PLATFORMS) {
      const matches = workflowMatrixEntries.filter((entry) => entry.id === platform.id);
      if (matches.length === 0) {
        problems.push(
          `release.yml 矩阵缺少平台 ${platform.id}：必须与真值源 scripts/cli-platforms.mjs 对齐`
        );
        continue;
      }
      const [entry] = matches;
      if (entry.runner !== platform.runner) {
        problems.push(
          `release.yml 矩阵平台 ${platform.id} 的 runner 为 ${JSON.stringify(entry.runner)}，` +
            `与真值源 scripts/cli-platforms.mjs 要求的 ${JSON.stringify(platform.runner)} 不一致`
        );
      }
      if (entry.required !== platform.required) {
        problems.push(
          `release.yml 矩阵平台 ${platform.id} 的 required 为 ${JSON.stringify(entry.required)}，` +
            `与真值源 scripts/cli-platforms.mjs 要求的 ${JSON.stringify(platform.required)} 不一致`
        );
      }
      if (entry.linuxDeps !== platform.linuxDeps) {
        problems.push(
          `release.yml 矩阵平台 ${platform.id} 的 linux_deps 为 ${JSON.stringify(entry.linuxDeps)}，` +
            `与真值源 scripts/cli-platforms.mjs 要求的 ${JSON.stringify(platform.linuxDeps)} 不一致`
        );
      }
    }
  }
  return { ok: problems.length === 0, problems };
}

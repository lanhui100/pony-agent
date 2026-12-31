import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

import {
  CLI_MANIFEST_ASSET,
  CLI_PLATFORMS,
  NOT_PUBLISHED_PLATFORMS,
  PUBLISHED_PLATFORM_IDS,
  assetNameFor,
  evaluateReleaseContract,
  parseClientManifestAssetConstant,
  parseClientPlatformVocabulary,
  parseWorkflowPlatformIds,
  platformFromAssetName,
} from "../scripts/cli-platforms.mjs";
import {
  buildCliManifest,
  collectArtifactEntries,
  sidecarContent,
} from "../scripts/build-cli-manifest.mjs";
import { checkCliReleaseContract } from "../scripts/check-cli-release-contract.mjs";

const UPDATER_REL = "crates/pony-agent-core/src/agent/updater.rs";
const WORKFLOW_REL = ".github/workflows/release.yml";

function sha256(buffer: Buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

type WorkflowMatrixEntry = {
  id: string;
  runner: string;
  required: boolean;
  linuxDeps: boolean;
};

/** 解析 build-cli 的 `matrix.include` 条目（id / runs_on / required / linux_deps）。 */
function parseWorkflowMatrix(workflowText: string): WorkflowMatrixEntry[] {
  const lines = workflowText.split(/\r?\n/);
  const entries: WorkflowMatrixEntry[] = [];
  for (let index = 0; index < lines.length; index += 1) {
    const head = /^(\s*)-\s*platform:\s*([A-Za-z0-9_-]+)\s*$/.exec(lines[index]);
    if (!head) continue;
    const dashIndent = head[1].length;
    const entry: WorkflowMatrixEntry = { id: head[2], runner: "", required: false, linuxDeps: false };
    for (let cursor = index + 1; cursor < lines.length; cursor += 1) {
      const line = lines[cursor];
      if (line.trim() === "") continue;
      const indent = /^(\s*)/.exec(line)![1].length;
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

/**
 * 契约（ADR 0108 + wave-p3）：客户端词表、发布矩阵真值源、release.yml 三处必须对齐。
 * 这组用例是 P0 现场故障的回归 —— 「客户端认 5 个平台、CI 只发 1 个」此前没有任何命令会红。
 */
describe("cli release contract (ADR 0108)", () => {
  it("HEAD 上三方对齐", () => {
    const verdict = checkCliReleaseContract();
    expect(verdict.problems).toEqual([]);
    expect(verdict.ok).toBe(true);
    expect(verdict.published.sort()).toEqual([...PUBLISHED_PLATFORM_IDS].sort());
  });

  it("release.yml 真的为每个发布平台准备了矩阵条目与 runner", () => {
    const workflowText = readFileSync(WORKFLOW_REL, "utf8");
    const ids = parseWorkflowPlatformIds(workflowText);
    expect(ids).toContain("linux-x86_64");
    expect(ids).toContain("linux-aarch64");
    expect(ids).toContain("windows-x86_64");
    // 2026-12-02 起 macOS CLI 制品暂停（runner 容量不可得），矩阵里不得再出现
    expect(ids).not.toContain("macos-aarch64");
    expect(ids).not.toContain("macos-x86_64");
    // 清单必须由脚本装配（内联 python/shell 重新长回来 = 绕开本文件这些用例）
    expect(workflowText).toContain("scripts/build-cli-manifest.mjs");
  });

  it("客户端词表覆盖全部发布平台，且已冻结的清单资产名未被改写", () => {
    const source = readFileSync(UPDATER_REL, "utf8");
    const vocabulary = parseClientPlatformVocabulary(source);
    for (const id of PUBLISHED_PLATFORM_IDS) {
      expect(vocabulary.has(id), `客户端必须认识发布平台 ${id}`).toBe(true);
    }
    expect(parseClientManifestAssetConstant(source)).toBe(CLI_MANIFEST_ASSET);
  });
});

/** 真值源（C-P3-1）：windows-x86_64 移出刻意不发布表，双必需平台。 */
describe("CLI 发布平台真值源（C-P3-1）", () => {
  it("发布矩阵 = linux-x86_64 / linux-aarch64 / windows-x86_64，必需平台为 linux-x86_64 + windows-x86_64", () => {
    expect([...CLI_PLATFORMS].map((platform) => platform.id).sort()).toEqual([
      "linux-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ]);
    expect(
      CLI_PLATFORMS.filter((platform) => platform.required).map((platform) => platform.id).sort()
    ).toEqual(["linux-x86_64", "windows-x86_64"]);
    expect(CLI_PLATFORMS.find((platform) => platform.id === "windows-x86_64")).toMatchObject({
      runner: "windows-latest",
      required: true,
      linuxDeps: false,
    });
    expect(CLI_PLATFORMS.find((platform) => platform.id === "linux-aarch64")).toMatchObject({
      required: false,
    });
  });

  it("PUBLISHED_PLATFORM_IDS 含三平台且不含 macOS", () => {
    expect([...PUBLISHED_PLATFORM_IDS].sort()).toEqual([
      "linux-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ]);
    expect(PUBLISHED_PLATFORM_IDS).not.toContain("macos-aarch64");
    expect(PUBLISHED_PLATFORM_IDS).not.toContain("macos-x86_64");
  });

  it("NOT_PUBLISHED_PLATFORMS 不再含 windows-x86_64，仍保留 macOS 两平台且与发布集合无交集", () => {
    const ids = NOT_PUBLISHED_PLATFORMS.map((entry) => entry.id);
    expect(ids).not.toContain("windows-x86_64");
    expect(ids).toContain("macos-x86_64");
    expect(ids).toContain("macos-aarch64");
    for (const id of PUBLISHED_PLATFORM_IDS) {
      expect(ids).not.toContain(id);
    }
  });
});

/** 资产命名与反解（C-P3-2）。 */
describe("资产命名与反解（C-P3-2）", () => {
  it("assetNameFor：windows-x86_64 带 .exe，linux 两平台无后缀不变", () => {
    expect(assetNameFor("windows-x86_64", "0.1.159")).toBe("pony-tui_0.1.159_windows-x86_64.exe");
    expect(assetNameFor("linux-x86_64", "0.1.159")).toBe("pony-tui_0.1.159_linux-x86_64");
    expect(assetNameFor("linux-aarch64", "0.1.159")).toBe("pony-tui_0.1.159_linux-aarch64");
  });

  it("platformFromAssetName：带 .exe 反解 windows，旧式名不变，无后缀 windows / 未知平台 / 错版本返回 null", () => {
    expect(platformFromAssetName("pony-tui_0.1.159_windows-x86_64.exe", "0.1.159")).toBe(
      "windows-x86_64"
    );
    expect(platformFromAssetName("pony-tui_0.1.159_linux-x86_64", "0.1.159")).toBe("linux-x86_64");
    expect(platformFromAssetName("pony-tui_0.1.159_linux-aarch64", "0.1.159")).toBe(
      "linux-aarch64"
    );
    // Lead 裁决：缺 `.exe` 的 windows 名是非法资产，fail-closed 返回 null
    expect(platformFromAssetName("pony-tui_0.1.159_windows-x86_64", "0.1.159")).toBeNull();
    expect(platformFromAssetName("pony-tui_0.1.159_macos-aarch64", "0.1.159")).toBeNull();
    expect(platformFromAssetName("pony-tui_0.1.159_linux-riscv64", "0.1.159")).toBeNull();
    expect(platformFromAssetName("pony-tui_0.1.158_windows-x86_64.exe", "0.1.159")).toBeNull();
  });
});

/** release.yml 静态契约（C-P3-4 / C-P3-5）。 */
describe("release.yml 静态契约（C-P3-4 / C-P3-5）", () => {
  it("矩阵条目的 runs_on / required / linux_deps 与 CLI_PLATFORMS 逐项一致", () => {
    const workflowText = readFileSync(WORKFLOW_REL, "utf8");
    const matrix = parseWorkflowMatrix(workflowText);
    expect(matrix).toHaveLength(3);
    expect(matrix.find((entry) => entry.id === "windows-x86_64")).toEqual({
      id: "windows-x86_64",
      runner: "windows-latest",
      required: true,
      linuxDeps: false,
    });
    expect(matrix.find((entry) => entry.id === "linux-aarch64")).toMatchObject({ required: false });
    const byId = (list: Array<Record<string, unknown>>) =>
      [...list].sort((left, right) => String(left.id).localeCompare(String(right.id)));
    expect(byId(matrix)).toEqual(
      byId(
        CLI_PLATFORMS.map((platform) => ({
          id: platform.id,
          runner: platform.runner,
          required: platform.required,
          linuxDeps: platform.linuxDeps,
        }))
      )
    );
  });

  it("build-cli 版本断言兼容 pony(.exe) 并产出 steps.ver.outputs.asset；上传路径使用该资产名", () => {
    const workflowText = readFileSync(WORKFLOW_REL, "utf8");
    expect(workflowText).toContain("pony --version");
    expect(workflowText).toContain("windows-latest");
    expect(workflowText).toContain("steps.ver.outputs.asset");
    expect(workflowText).toMatch(/target\/release\/pony\.exe|\[\s*-f\s+[^\]]*\.exe[^\]]*\]/);
    expect(workflowText).toMatch(/path:\s*\$\{\{\s*steps\.ver\.outputs\.asset\s*\}\}/);
    expect(workflowText).toContain("cargo build --release --locked -p pony-tui --bin pony");
  });

  it("publish-cli Verify 段按清单 .platforms[].asset 核对，不再重拼旧资产名", () => {
    const workflowText = readFileSync(WORKFLOW_REL, "utf8");
    const start = workflowText.indexOf("Verify CLI manifest on draft release");
    expect(start).toBeGreaterThan(-1);
    const end = workflowText.indexOf("\n  publish-release:", start);
    const verifySection = workflowText.slice(start, end === -1 ? workflowText.length : end);
    expect(verifySection).toContain(".platforms");
    expect(verifySection).toContain(".asset");
    expect(verifySection).not.toContain("pony-tui_${ver}_${platform}");
  });

  it("上传 glob 仍覆盖 .exe/.sha256 资产与清单，清单仍由 scripts/build-cli-manifest.mjs 装配", () => {
    const workflowText = readFileSync(WORKFLOW_REL, "utf8");
    expect(workflowText).toContain("scripts/build-cli-manifest.mjs");
    expect(workflowText).toContain("--bin pony");
    expect(workflowText).toMatch(/pony-tui_"?\$\{ver\}"?_\*/);
    expect(workflowText).toContain("dist-cli/pony-cli-latest.json");
  });
});

/** 变异用例：任何一条规则被绕过都必须能红，否则门禁只是装饰。 */
describe("evaluateReleaseContract 变异", () => {
  const good = {
    clientVocabulary: new Set([
      "linux-x86_64",
      "linux-aarch64",
      "macos-aarch64",
      "macos-x86_64",
      "windows-x86_64",
    ]),
    workflowPlatformIds: [...PUBLISHED_PLATFORM_IDS],
    assetConstant: CLI_MANIFEST_ASSET,
  };

  it("CI 少发一个平台（回到「只发 linux-x86_64」）⇒ 红", () => {
    const verdict = evaluateReleaseContract({ ...good, workflowPlatformIds: ["linux-x86_64"] });
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toContain("与真值源");
  });

  it("CI 偷偷加一个客户端不认识的平台 ⇒ 红（死制品）", () => {
    const verdict = evaluateReleaseContract({
      // 客户端只认 x86_64：发布集合里的 linux-aarch64 就成了没人能选中的死制品
      clientVocabulary: new Set(["linux-x86_64"]),
      workflowPlatformIds: ["linux-x86_64", "linux-aarch64"],
      assetConstant: CLI_MANIFEST_ASSET,
    });
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toContain("死制品");
  });

  it("workflow 写了真值源里没登记的平台 ⇒ 红，并点名要改 cli-platforms.mjs", () => {
    const verdict = evaluateReleaseContract({
      ...good,
      workflowPlatformIds: [...PUBLISHED_PLATFORM_IDS, "linux-riscv64"],
    });
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toContain("cli-platforms.mjs");
  });

  it("windows-x86_64 已登记进发布矩阵 ⇒ 矩阵含它不再红", () => {
    const verdict = evaluateReleaseContract({
      ...good,
      workflowPlatformIds: ["linux-x86_64", "linux-aarch64", "windows-x86_64"],
    });
    expect(verdict.problems).toEqual([]);
    expect(verdict.ok).toBe(true);
  });

  it("仍在「刻意不发布」表里的 macOS 平台被塞进矩阵 ⇒ 红", () => {
    const macosIds = NOT_PUBLISHED_PLATFORMS.map((entry) => entry.id).filter((id) =>
      id.startsWith("macos-")
    );
    expect(macosIds.length).toBeGreaterThan(0);
    for (const macosId of macosIds) {
      const verdict = evaluateReleaseContract({
        ...good,
        workflowPlatformIds: [...PUBLISHED_PLATFORM_IDS, macosId],
      });
      expect(verdict.ok).toBe(false);
      const joined = verdict.problems.join("\n");
      expect(joined).toContain("矩阵");
      expect(joined).toContain(macosId);
    }
  });

  it("清单资产名被改名 ⇒ 红（存量二进制会静默断更）", () => {
    const verdict = evaluateReleaseContract({ ...good, assetConstant: "pony-tui-latest.json" });
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toContain("发现不到更新");
  });
});

describe("buildCliManifest 装配契约", () => {
  const entry = (platform = "linux-x86_64", overrides: Record<string, unknown> = {}) => ({
    platform,
    asset: assetNameFor(platform, "0.1.159"),
    sha256: "a".repeat(64),
    size: 1234,
    ...overrides,
  });
  const base = { version: "0.1.159", generatedAt: "2026-11-09T00:00:00Z" };
  const requiredEntries = () => [entry("linux-x86_64"), entry("windows-x86_64")];

  it("产出 schema/surface/version/generated_at/platforms，形状与客户端 CliManifest 一致", () => {
    const manifest = buildCliManifest({
      ...base,
      entries: [
        entry("linux-x86_64"),
        entry("windows-x86_64", { sha256: "b".repeat(64), size: 4321 }),
      ],
    });
    expect(manifest).toEqual({
      schema: "pony-cli-manifest",
      surface: "cli",
      version: "0.1.159",
      generated_at: "2026-11-09T00:00:00Z",
      platforms: {
        "linux-x86_64": { asset: "pony-tui_0.1.159_linux-x86_64", sha256: "a".repeat(64), size: 1234 },
        "windows-x86_64": {
          asset: "pony-tui_0.1.159_windows-x86_64.exe",
          sha256: "b".repeat(64),
          size: 4321,
        },
      },
    });
  });

  it("多平台按 key 排序，且每个平台的资产名必须带自己的平台后缀（Windows 带 .exe）", () => {
    const manifest = buildCliManifest({
      ...base,
      entries: [
        entry("windows-x86_64", { sha256: "d".repeat(64), size: 30 }),
        entry("linux-x86_64", { sha256: "b".repeat(64), size: 10 }),
        entry("linux-aarch64", { sha256: "c".repeat(64), size: 20 }),
      ],
    });
    expect(Object.keys(manifest.platforms)).toEqual([
      "linux-aarch64",
      "linux-x86_64",
      "windows-x86_64",
    ]);
    expect(manifest.platforms["windows-x86_64"].asset).toBe("pony-tui_0.1.159_windows-x86_64.exe");
    for (const id of Object.keys(manifest.platforms)) {
      expect(manifest.platforms[id].asset).toBe(assetNameFor(id, "0.1.159"));
    }
  });

  it("fail-closed：空条目 / 非法版本 / 非小写 hex / 非正 size / 重复平台 / 资产名漂移 / 未登记平台 / 时间戳非法", () => {
    expect(() => buildCliManifest({ ...base, entries: [] })).toThrow(/没有任何平台制品/);
    expect(() => buildCliManifest({ ...base, version: "0.1", entries: requiredEntries() })).toThrow(
      /版本非法/
    );
    expect(() =>
      buildCliManifest({ ...base, entries: [entry("linux-x86_64", { sha256: "A".repeat(64) })] })
    ).toThrow(/64 位小写/);
    expect(() =>
      buildCliManifest({ ...base, entries: [entry("linux-x86_64", { size: 0 })] })
    ).toThrow(/size 非法/);
    expect(() => buildCliManifest({ ...base, entries: [entry(), entry()] })).toThrow(/重复条目/);
    expect(() =>
      buildCliManifest({
        ...base,
        entries: [entry("linux-x86_64", { asset: "pony-tui_0.1.159_linux" })],
      })
    ).toThrow(/资产名漂移/);
    expect(() =>
      buildCliManifest({
        ...base,
        entries: [entry("macos-aarch64", { asset: "pony-tui_0.1.159_macos-aarch64" })],
      })
    ).toThrow(/未登记的平台/);
    expect(() =>
      buildCliManifest({
        version: "0.1.159",
        generatedAt: "2026-11-09 00:00",
        entries: requiredEntries(),
      })
    ).toThrow(/RFC3339/);
  });

  it("必需平台缺失 ⇒ 拒绝出清单（仅带边缘平台 linux-aarch64）", () => {
    expect(() =>
      buildCliManifest({
        ...base,
        entries: [entry("linux-aarch64", { sha256: "d".repeat(64), size: 5 })],
      })
    ).toThrow(/必需平台/);
  });

  it("双必需平台：只有 linux-x86_64（缺 windows-x86_64）⇒ 拒绝出清单", () => {
    expect(() => buildCliManifest({ ...base, entries: [entry("linux-x86_64")] })).toThrow(
      /必需平台/
    );
  });

  it("双必需平台：windows-x86_64 + linux-aarch64（缺 linux-x86_64）⇒ 拒绝出清单", () => {
    expect(() =>
      buildCliManifest({
        ...base,
        entries: [
          entry("windows-x86_64", { asset: "pony-tui_0.1.159_windows-x86_64.exe" }),
          entry("linux-aarch64"),
        ],
      })
    ).toThrow(/必需平台/);
  });

  it("--no-required 语义：requirePlatform: null 允许只带边缘平台出清单", () => {
    const manifest = buildCliManifest({
      ...base,
      requirePlatform: null,
      entries: [entry("linux-aarch64", { sha256: "e".repeat(64), size: 7 })],
    });
    expect(Object.keys(manifest.platforms)).toEqual(["linux-aarch64"]);
    expect(manifest.platforms["linux-aarch64"]).toEqual({
      asset: "pony-tui_0.1.159_linux-aarch64",
      sha256: "e".repeat(64),
      size: 7,
    });
  });

  it("旁证文件格式 = GNU sha256sum 原生 `<hex>  <文件名>`（两空格 + 换行）", () => {
    expect(sidecarContent("pony-tui_0.1.159_linux-x86_64", "f".repeat(64))).toBe(
      `${"f".repeat(64)}  pony-tui_0.1.159_linux-x86_64\n`
    );
  });
});

describe("collectArtifactEntries 扫描制品目录", () => {
  const createdDirs: string[] = [];

  function fixtureDir(files: Record<string, string>) {
    const dir = mkdtempSync(path.join(tmpdir(), "cli-manifest-"));
    createdDirs.push(dir);
    for (const [name, content] of Object.entries(files)) {
      writeFileSync(path.join(dir, name), content);
    }
    return dir;
  }

  afterEach(() => {
    for (const dir of createdDirs.splice(0)) {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("按发布矩阵收条目，sha256 与 size 来自真实字节；旁证/清单文件忽略", async () => {
    const payload = "pony-binary";
    const dir = fixtureDir({
      [assetNameFor("linux-x86_64", "0.1.159")]: payload,
      [assetNameFor("linux-aarch64", "0.1.159")]: "arm-payload",
      [`${assetNameFor("linux-x86_64", "0.1.159")}.sha256`]: "stale",
      [CLI_MANIFEST_ASSET]: "stale",
      "unrelated.txt": "x",
    });
    const entries = await collectArtifactEntries(dir, "0.1.159");
    expect(entries.map((item) => item.platform).sort()).toEqual(["linux-aarch64", "linux-x86_64"]);
    const linux = entries.find((item) => item.platform === "linux-x86_64");
    expect(linux?.sha256).toBe(sha256(Buffer.from(payload)));
    expect(linux?.size).toBe(Buffer.byteLength(payload));
  });

  it("windows-x86_64 的 `.exe` 资产：平台、sha256、size 正确", async () => {
    const payload = "windows-exe-payload";
    const asset = "pony-tui_0.1.159_windows-x86_64.exe";
    expect(assetNameFor("windows-x86_64", "0.1.159")).toBe(asset);
    const dir = fixtureDir({
      [assetNameFor("linux-x86_64", "0.1.159")]: "linux-payload",
      [asset]: payload,
    });
    const entries = await collectArtifactEntries(dir, "0.1.159");
    expect(entries.map((item) => item.platform).sort()).toEqual(["linux-x86_64", "windows-x86_64"]);
    expect(entries.find((item) => item.platform === "windows-x86_64")).toEqual({
      platform: "windows-x86_64",
      asset,
      sha256: sha256(Buffer.from(payload)),
      size: Buffer.byteLength(payload),
    });
  });

  it("缺少 `.exe` 后缀的 windows-x86_64 资产 ⇒ 判为未登记的资产", async () => {
    const dir = fixtureDir({
      [assetNameFor("linux-x86_64", "0.1.159")]: "x",
      "pony-tui_0.1.159_windows-x86_64": "y",
    });
    await expect(collectArtifactEntries(dir, "0.1.159")).rejects.toThrow(/未登记的资产/);
  });

  it("未知平台资产（pony-tui_<ver>_macos-aarch64）⇒ 抛错", async () => {
    const dir = fixtureDir({
      [assetNameFor("linux-x86_64", "0.1.159")]: "x",
      "pony-tui_0.1.159_macos-aarch64": "y",
    });
    await expect(collectArtifactEntries(dir, "0.1.159")).rejects.toThrow(/未登记的资产/);
  });

  it("必需平台没有制品 ⇒ 与 buildCliManifest 串联后整轮拦下", async () => {
    const dir = fixtureDir({ [assetNameFor("linux-aarch64", "0.1.159")]: "y" });
    const entries = await collectArtifactEntries(dir, "0.1.159");
    expect(() =>
      buildCliManifest({ version: "0.1.159", generatedAt: "2026-11-09T00:00:00Z", entries })
    ).toThrow(/必需平台/);
  });
});

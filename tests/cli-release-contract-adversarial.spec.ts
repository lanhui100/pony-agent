import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

import { CLI_MANIFEST_ASSET, assetNameFor, platformFromAssetName } from "../scripts/cli-platforms.mjs";
import { buildCliManifest, collectArtifactEntries } from "../scripts/build-cli-manifest.mjs";
import { checkCliReleaseContract } from "../scripts/check-cli-release-contract.mjs";

const UPDATER_REL = "crates/pony-agent-core/src/agent/updater.rs";
const WORKFLOW_REL = ".github/workflows/release.yml";
const VERSION = "0.1.159";
const GENERATED_AT = "2026-12-17T00:00:00Z";
const WINDOWS_PLATFORM = "windows-x86_64";

const realUpdater = readFileSync(UPDATER_REL, "utf8");
const realWorkflow = readFileSync(WORKFLOW_REL, "utf8");

const tempDirs: string[] = [];
afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) rmSync(dir, { recursive: true, force: true });
  }
});

function sha256(content: string | Buffer) {
  return createHash("sha256").update(content).digest("hex");
}

function splitLinesWithEndings(text: string): string[] {
  const lines: string[] = [];
  let start = 0;
  for (let index = 0; index < text.length; index += 1) {
    if (text[index] === "\n") {
      lines.push(text.slice(start, index + 1));
      start = index + 1;
    }
  }
  if (start < text.length) lines.push(text.slice(start));
  return lines;
}

interface PlatformBlock {
  indent: string;
  start: number;
  end: number;
  text: string;
}

/** 按行定位 matrix.include 里某个 `- platform: <id>` 条目及其属性行（缩进更深的连续行）。 */
function findPlatformBlock(text: string, platform: string): PlatformBlock | null {
  const lines = splitLinesWithEndings(text);
  let offset = 0;
  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    const match = /^([ \t]*)-[ \t]*platform:[ \t]*([A-Za-z0-9_-]+)[ \t]*\r?\n?$/.exec(line);
    if (!match || match[2] !== platform) {
      offset += line.length;
      continue;
    }
    const indent = match[1];
    const start = offset;
    let end = offset + line.length;
    for (let cursor = index + 1; cursor < lines.length; cursor += 1) {
      const next = lines[cursor];
      const leading = /^([ \t]*)\S/.exec(next);
      if (!leading || leading[1].length <= indent.length) break;
      end += next.length;
    }
    return { indent, start, end, text: text.slice(start, end) };
  }
  return null;
}

function windowsBlock(indent: string): string {
  const propertyIndent = `${indent}  `;
  return [
    `${indent}- platform: ${WINDOWS_PLATFORM}`,
    `${propertyIndent}runs_on: windows-latest`,
    `${propertyIndent}required: true`,
    `${propertyIndent}linux_deps: false`,
    "",
  ].join("\n");
}

/** 真实文本已含 windows 条目则原样返回；否则在 linux-aarch64 条目后注入标准 windows 块。 */
function workflowWithWindows(text: string): string {
  if (findPlatformBlock(text, WINDOWS_PLATFORM)) return text;
  const anchor = findPlatformBlock(text, "linux-aarch64");
  if (!anchor) throw new Error("夹具前提：release.yml 的 matrix.include 必须含 linux-aarch64 条目");
  return `${text.slice(0, anchor.end)}${windowsBlock(anchor.indent)}${text.slice(anchor.end)}`;
}

function mutateWindowsBlock(text: string, mutate: (block: string) => string): string {
  const block = findPlatformBlock(text, WINDOWS_PLATFORM);
  if (!block) throw new Error("夹具前提：基线文本必须含 windows-x86_64 矩阵块");
  const mutated = mutate(block.text);
  expect(mutated, "变异必须真的改到 windows-x86_64 块文本").not.toBe(block.text);
  return text.slice(0, block.start) + mutated + text.slice(block.end);
}

function repoWithWorkflow(workflowText: string): string {
  const root = mkdtempSync(path.join(tmpdir(), "cli-release-l2at-"));
  const updaterPath = path.join(root, UPDATER_REL);
  const workflowPath = path.join(root, WORKFLOW_REL);
  mkdirSync(path.dirname(updaterPath), { recursive: true });
  mkdirSync(path.dirname(workflowPath), { recursive: true });
  writeFileSync(updaterPath, realUpdater);
  writeFileSync(workflowPath, workflowText);
  tempDirs.push(root);
  return root;
}

function manifestEntry(platform: string, overrides: Record<string, unknown> = {}) {
  return {
    platform,
    asset: assetNameFor(platform, VERSION),
    sha256: "a".repeat(64),
    size: 1234,
    ...overrides,
  };
}

/** L2-AT：workflow 文本篡改注入（checkCliReleaseContract 临时仓夹具）。 */
describe("L2-AT workflow 篡改注入（checkCliReleaseContract）", () => {
  it("正例对照：含 windows-x86_64 条目的 release.yml 在临时仓通过门禁", () => {
    const base = workflowWithWindows(realWorkflow);
    const verdict = checkCliReleaseContract(repoWithWorkflow(base));
    expect(verdict.problems).toEqual([]);
    expect(verdict.ok).toBe(true);
  });

  it("变异 A：删除 windows-x86_64 矩阵条目 ⇒ 门禁必须红", () => {
    const base = workflowWithWindows(realWorkflow);
    const block = findPlatformBlock(base, WINDOWS_PLATFORM);
    expect(block).not.toBeNull();
    const mutated = `${base.slice(0, block!.start)}${base.slice(block!.end)}`;
    expect(mutated).not.toBe(base);

    const verdict = checkCliReleaseContract(repoWithWorkflow(mutated));
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toMatch(/windows-x86_64|必需平台|矩阵|平台/);
  });

  it("变异 B：windows 条目 runs_on 从 windows-latest 改成 ubuntu-latest ⇒ 门禁必须红", () => {
    const base = workflowWithWindows(realWorkflow);
    const mutated = mutateWindowsBlock(base, (block) =>
      block.replace(/runs_on:[ \t]*windows-latest/, "runs_on: ubuntu-latest")
    );
    expect(mutated).not.toBe(base);

    const verdict = checkCliReleaseContract(repoWithWorkflow(mutated));
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toMatch(/runner|windows-x86_64|矩阵|平台/i);
  });

  it("变异 C：windows 条目 required 从 true 改成 false ⇒ 门禁必须红", () => {
    const base = workflowWithWindows(realWorkflow);
    const mutated = mutateWindowsBlock(base, (block) =>
      block.replace(/required:[ \t]*true/, "required: false")
    );
    expect(mutated).not.toBe(base);

    const verdict = checkCliReleaseContract(repoWithWorkflow(mutated));
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toMatch(/required|windows-x86_64|矩阵|平台/i);
  });

  it("变异 D：windows 条目整块换成未知平台 windows-arm64（保留属性行）⇒ 门禁必须红", () => {
    const base = workflowWithWindows(realWorkflow);
    const mutated = mutateWindowsBlock(base, (block) =>
      block.replace(/platform:[ \t]*windows-x86_64/, "platform: windows-arm64")
    );
    expect(mutated).not.toBe(base);

    const verdict = checkCliReleaseContract(repoWithWorkflow(mutated));
    expect(verdict.ok).toBe(false);
    expect(verdict.problems.join("\n")).toMatch(/windows-arm64|未登记|矩阵|平台/);
  });
});

/** L2-AT：必需平台缺失注入。 */
describe("L2-AT 必需平台缺失（buildCliManifest）", () => {
  it("只有 linux-x86_64 + linux-aarch64、缺 windows-x86_64 ⇒ throw /必需平台/", () => {
    expect(() =>
      buildCliManifest({
        version: VERSION,
        generatedAt: GENERATED_AT,
        entries: [
          manifestEntry("linux-x86_64"),
          manifestEntry("linux-aarch64", { sha256: "b".repeat(64), size: 64 }),
        ],
      })
    ).toThrow(/必需平台/);
  });

  it("只有 windows-x86_64、缺 linux-x86_64 ⇒ throw /必需平台/", () => {
    expect(() =>
      buildCliManifest({
        version: VERSION,
        generatedAt: GENERATED_AT,
        entries: [manifestEntry("windows-x86_64")],
      })
    ).toThrow(/必需平台/);
  });
});

/** L2-AT：畸形/恶意资产名注入。 */
describe("L2-AT 畸形资产名注入（assetNameFor / platformFromAssetName）", () => {
  it("windows-x86_64 资产名必须以 .exe 结尾，linux 资产名不得带 .exe", () => {
    expect(assetNameFor("windows-x86_64", VERSION)).toBe(`pony-tui_${VERSION}_windows-x86_64.exe`);
    expect(assetNameFor("windows-x86_64", VERSION)).toMatch(/\.exe$/);
    expect(assetNameFor("linux-x86_64", VERSION)).not.toContain(".exe");
  });

  it("platformFromAssetName 只认带 .exe 的 windows 资产；无 .exe/错版本/错平台/乱码均返回 null", () => {
    expect(platformFromAssetName(`pony-tui_${VERSION}_windows-x86_64.exe`, VERSION)).toBe(
      "windows-x86_64"
    );
    expect(platformFromAssetName(`pony-tui_${VERSION}_windows-x86_64`, VERSION)).toBeNull();
    expect(platformFromAssetName(`pony-tui_${VERSION}_windows-x86_64.exe`, "0.1.160")).toBeNull();
    expect(platformFromAssetName(`pony-tui_${VERSION}_windows-arm64.exe`, VERSION)).toBeNull();
    expect(platformFromAssetName(`pony-tui_${VERSION}_macos-x86_64`, VERSION)).toBeNull();
    expect(platformFromAssetName("garbage", VERSION)).toBeNull();
    expect(platformFromAssetName(`not-prefix_${VERSION}_windows-x86_64.exe`, VERSION)).toBeNull();
  });
});

/** L2-AT：制品目录扫描对抗。 */
describe("L2-AT 制品目录扫描（collectArtifactEntries）", () => {
  function artifactDir(files: Record<string, string>) {
    const dir = mkdtempSync(path.join(tmpdir(), "cli-artifact-l2at-"));
    for (const [name, content] of Object.entries(files)) {
      writeFileSync(path.join(dir, name), content);
    }
    tempDirs.push(dir);
    return dir;
  }

  it("合法 windows .exe 被按资产名收录并正确计算 sha256/size", async () => {
    const payload = "windows-binary-payload";
    const dir = artifactDir({
      [assetNameFor("linux-x86_64", VERSION)]: "linux-binary-payload",
      [`pony-tui_${VERSION}_windows-x86_64.exe`]: payload,
      [`pony-tui_${VERSION}_linux-x86_64.sha256`]: "stale-sidecar",
      [CLI_MANIFEST_ASSET]: "{}",
    });

    const entries = await collectArtifactEntries(dir, VERSION);
    expect(entries.find((entry) => entry.platform === "windows-x86_64")).toEqual({
      platform: "windows-x86_64",
      asset: `pony-tui_${VERSION}_windows-x86_64.exe`,
      sha256: sha256(Buffer.from(payload)),
      size: Buffer.byteLength(payload),
    });
  });

  it("大写 .EXE 变体不被识别 ⇒ 抛 /未登记的资产/（fail-closed）", async () => {
    // 仅放 .EXE（不与小写 .exe 共处同目录），避免 Windows NTFS 大小写不敏感覆盖并保留原小写名
    const dir = artifactDir({
      [assetNameFor("linux-x86_64", VERSION)]: "linux-binary-payload",
      [`pony-tui_${VERSION}_windows-x86_64.EXE`]: "upper",
    });
    await expect(collectArtifactEntries(dir, VERSION)).rejects.toThrow(/未登记的资产/);
  });

  it("不带 .exe 的旧式 windows 资产名 ⇒ 抛 /未登记的资产/（fail-closed）", async () => {
    const dir = artifactDir({
      [assetNameFor("linux-x86_64", VERSION)]: "linux-binary-payload",
      [`pony-tui_${VERSION}_windows-x86_64`]: "no-suffix",
    });
    await expect(collectArtifactEntries(dir, VERSION)).rejects.toThrow(/未登记的资产/);
  });
});

/** L2-AT：畸形清单/版本边界。 */
describe("L2-AT 畸形清单与版本边界（buildCliManifest）", () => {
  it("版本尾空格或 v 前缀 ⇒ throw（不接受宽容规范化）", () => {
    for (const badVersion of [`${VERSION} `, `v${VERSION}`]) {
      expect(() =>
        buildCliManifest({
          version: badVersion,
          generatedAt: GENERATED_AT,
          entries: [
            {
              platform: "linux-x86_64",
              asset: assetNameFor("linux-x86_64", badVersion),
              sha256: "a".repeat(64),
              size: 1234,
            },
          ],
        })
      ).toThrow(/版本|非法|version/i);
    }
  });

  it("windows 条目资产名写成不带 .exe ⇒ throw /资产名漂移|未登记/（绿相应精确 资产名漂移）", () => {
    expect(() =>
      buildCliManifest({
        version: VERSION,
        generatedAt: GENERATED_AT,
        entries: [
          {
            platform: "windows-x86_64",
            asset: `pony-tui_${VERSION}_windows-x86_64`,
            sha256: "a".repeat(64),
            size: 1234,
          },
        ],
      })
    ).toThrow(/资产名漂移|未登记/);
  });
});

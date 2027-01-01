/**
 * [RED PHASE: STATIC-ONLY CONTRACT TESTS]
 *
 * CI / Release 流水线性能优化（P0 + P1）冻结契约静态断言。
 * 遵循 tests/pre-flight-release-workflow.spec.ts 约定，使用 process.cwd() + readFileSync
 * 读取仓库根下的 Cargo.toml、src-tauri/Cargo.toml 与三个 GitHub Actions 工作流原文。
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const rootDir = process.cwd();
const rootCargoToml = readFileSync(join(rootDir, "Cargo.toml"), "utf8");
const tauriCargoToml = readFileSync(join(rootDir, "src-tauri", "Cargo.toml"), "utf8");
const releaseWorkflow = readFileSync(join(rootDir, ".github", "workflows", "release.yml"), "utf8");
const ciWorkflow = readFileSync(join(rootDir, ".github", "workflows", "ci.yml"), "utf8");
const nightlyWorkflow = readFileSync(
  join(rootDir, ".github", "workflows", "nightly-regression.yml"),
  "utf8"
);

function extractTomlSection(content: string, sectionName: string): string {
  const escaped = sectionName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const headerRe = new RegExp(`^\\[${escaped}\\]\\s*$`, "m");
  const match = headerRe.exec(content);
  if (!match) return "";
  const start = match.index + match[0].length;
  const rest = content.slice(start);
  const nextHeader = rest.search(/^\[[^\]]+\]\s*$/m);
  return nextHeader >= 0 ? rest.slice(0, nextHeader) : rest;
}

function extractJob(workflow: string, jobName: string): string {
  const lines = workflow.split("\n");
  const startRe = new RegExp(`^  ${jobName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}:\\s*$`);
  const startIdx = lines.findIndex((l) => startRe.test(l));
  if (startIdx < 0) return "";
  let endIdx = lines.length;
  for (let i = startIdx + 1; i < lines.length; i++) {
    if (/^  [A-Za-z0-9_-]+:\s*$/.test(lines[i])) {
      endIdx = i;
      break;
    }
  }
  return lines.slice(startIdx, endIdx).join("\n");
}

function extractNeeds(jobBlock: string): string[] {
  const inline = jobBlock.match(/^\s{4}needs:\s*\[([^\]]+)\]\s*$/m);
  if (inline) {
    return inline[1]
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
  }
  const single = jobBlock.match(/^\s{4}needs:\s*([A-Za-z0-9_-]+)\s*$/m);
  if (single) {
    return [single[1].trim()];
  }
  const blockMatch = jobBlock.match(/^\s{4}needs:\s*\n((?:\s{6,}-\s*[A-Za-z0-9_-]+\s*\n?)+)/m);
  if (blockMatch) {
    return blockMatch[1]
      .split("\n")
      .map((l) => l.replace(/^\s*-\s*/, "").trim())
      .filter(Boolean);
  }
  return [];
}

function extractStepBlocks(jobBlock: string, matcher: RegExp): string[] {
  const lines = jobBlock.split("\n");
  const steps: string[] = [];
  let current: string[] | null = null;
  for (const line of lines) {
    if (/^      - /.test(line)) {
      if (current) steps.push(current.join("\n"));
      current = [line];
    } else if (current) {
      current.push(line);
    }
  }
  if (current) steps.push(current.join("\n"));
  return steps.filter((s) => matcher.test(s));
}

function stripComments(yaml: string): string {
  return yaml
    .split("\n")
    .filter((l) => !l.trimStart().startsWith("#"))
    .join("\n");
}

describe("CI / Release 性能优化冻结契约（P0 + P1）", () => {
  describe("1. Cargo.toml ([profile.release])", () => {
    it("在 [profile.release] 下声明 strip = \"symbols\" 或 strip = true", () => {
      const releaseProfile = extractTomlSection(rootCargoToml, "profile.release");
      expect(releaseProfile).not.toBe("");
      expect(releaseProfile).toMatch(/^\s*strip\s*=\s*(?:"symbols"|true)\s*$/m);
    });
  });

  describe("2. src-tauri/Cargo.toml ([lib])", () => {
    it("crate-type 仅包含 [\"rlib\"]，且不含 \"staticlib\" 或 \"cdylib\"", () => {
      const libSection = extractTomlSection(tauriCargoToml, "lib");
      expect(libSection).not.toBe("");
      const match = libSection.match(/^\s*crate-type\s*=\s*\[([^\]]*)\]\s*$/m);
      expect(match, "src-tauri/Cargo.toml [lib] 缺少 crate-type 数组").not.toBeNull();
      const types = (match?.[1] ?? "")
        .split(",")
        .map((t) => t.trim().replace(/^["']|["']$/g, ""))
        .filter(Boolean);
      expect(types).toEqual(["rlib"]);
      expect(types).not.toContain("staticlib");
      expect(types).not.toContain("cdylib");
    });
  });

  describe("3. .github/workflows/release.yml", () => {
    it("build-and-release 与 build-cli 均包含 Windows Defender 排除（build-cli 中须有 Windows OS 守卫）", () => {
      const buildAndRelease = extractJob(releaseWorkflow, "build-and-release");
      const buildCli = extractJob(releaseWorkflow, "build-cli");
      expect(buildAndRelease).not.toBe("");
      expect(buildCli).not.toBe("");

      const defenderRe = /Add-MpPreference\s+-ExclusionPath\s+\$env:GITHUB_WORKSPACE,\s*\$cargoDir/;
      expect(buildAndRelease).toMatch(defenderRe);

      const cliDefenderSteps = extractStepBlocks(buildCli, defenderRe);
      expect(cliDefenderSteps.length).toBeGreaterThanOrEqual(1);
      expect(
        cliDefenderSteps[0],
        "build-cli 的 Defender 排除步骤必须限定在 Windows runner 执行"
      ).toMatch(/if:\s*[^\n]*(?:runner\.os\s*==\s*'Windows'|matrix\.platform\s*==\s*'windows-x86_64'|!matrix\.linux_deps)/);
    });

    it("build-and-release 不再执行 npm run test:unit（已移出 Windows 关键路径）", () => {
      const buildAndRelease = extractJob(releaseWorkflow, "build-and-release");
      expect(buildAndRelease).not.toBe("");
      expect(stripComments(buildAndRelease)).not.toMatch(/npm\s+run\s+test:unit/);
    });

    it("存在并行 frontend-check job（ubuntu-latest, needs: preflight），检出目标 tag 全量历史并运行 npm run test:unit", () => {
      const frontendCheck = extractJob(releaseWorkflow, "frontend-check");
      expect(frontendCheck, "缺少 frontend-check job").not.toBe("");
      expect(frontendCheck).toMatch(/^\s{4}runs-on:\s*ubuntu-latest\s*$/m);
      expect(extractNeeds(frontendCheck)).toEqual(["preflight"]);
      expect(stripComments(frontendCheck)).toMatch(/npm\s+run\s+test:unit/);

      const checkoutSteps = extractStepBlocks(frontendCheck, /uses:\s*actions\/checkout@v4/);
      expect(checkoutSteps.length).toBeGreaterThanOrEqual(1);
      expect(checkoutSteps[0]).toContain("ref: ${{ github.event.inputs.tag || github.ref }}");
      expect(checkoutSteps[0]).toMatch(/^\s*fetch-depth:\s*0\s*$/m);
      expect(checkoutSteps[0]).toMatch(/^\s*fetch-tags:\s*true\s*$/m);
    });

    it("build-cli 在 Windows 上保留 rust-lld（不得用全局 RUSTFLAGS: \"-D warnings\" 覆盖 .cargo/config.toml），Linux 保持 RUSTFLAGS: \"-D warnings\"", () => {
      const buildCli = extractJob(releaseWorkflow, "build-cli");
      expect(buildCli).not.toBe("");
      const buildSteps = extractStepBlocks(buildCli, /cargo build --release --locked -p pony-tui --bin pony/);
      expect(buildSteps.length).toBeGreaterThanOrEqual(1);

      const combined = buildSteps.join("\n");
      expect(combined).toContain("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS");
      expect(combined).toMatch(
        /CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS[^\n]*-C\s+linker=rust-lld[^\n]*-D\s+warnings|CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS[^\n]*-D\s+warnings[^\n]*-C\s+linker=rust-lld/
      );
      expect(combined).toMatch(/RUSTFLAGS:\s*["']?-D warnings["']?/);

      // 不允许无平台区分的单个 build step 同时携带全局 RUSTFLAGS: "-D warnings"
      if (buildSteps.length === 1) {
        expect(stripComments(buildSteps[0])).not.toMatch(/^\s+RUSTFLAGS:\s*["']-D warnings["']\s*$/m);
      } else {
        const winStep = buildSteps.find((s) =>
          /runner\.os\s*==\s*'Windows'|matrix\.platform\s*==\s*'windows-x86_64'|!matrix\.linux_deps/.test(s)
        );
        const linuxStep = buildSteps.find((s) =>
          /runner\.os\s*==\s*'Linux'|matrix\.linux_deps/.test(s)
        );
        expect(winStep, "build-cli 缺少 Windows 构建步骤").toBeDefined();
        expect(linuxStep, "build-cli 缺少 Linux 构建步骤").toBeDefined();
        expect(stripComments(winStep ?? "")).not.toMatch(/^\s+RUSTFLAGS:\s*["']-D warnings["']\s*$/m);
        expect(winStep ?? "").toContain("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS");
        expect(linuxStep ?? "").toMatch(/RUSTFLAGS:\s*["']?-D warnings["']?/);
      }
    });

    it("build-and-release 与 build-cli 的 rust-cache 使用 v1 prefix-key 且仅在 main 上 save-if", () => {
      const buildAndRelease = extractJob(releaseWorkflow, "build-and-release");
      const buildCli = extractJob(releaseWorkflow, "build-cli");
      const mainSaveIf = "save-if: ${{ github.ref == 'refs/heads/main' }}";

      const relCaches = extractStepBlocks(buildAndRelease, /uses:\s*Swatinem\/rust-cache@v2/);
      expect(relCaches.length).toBe(1);
      expect(relCaches[0]).toMatch(/prefix-key:\s*v1-rust-release\s*$/m);
      expect(relCaches[0]).toContain(mainSaveIf);

      const cliCaches = extractStepBlocks(buildCli, /uses:\s*Swatinem\/rust-cache@v2/);
      expect(cliCaches.length).toBe(1);
      expect(cliCaches[0]).toMatch(/prefix-key:\s*v1-rust-release-cli\s*$/m);
      expect(cliCaches[0]).toContain(mainSaveIf);
    });

    it("build-and-release 与 build-cli 均接入可选 sccache（vars.SCCACHE_BUCKET != '' 门控，不硬失败）", () => {
      for (const jobName of ["build-and-release", "build-cli"] as const) {
        const job = extractJob(releaseWorkflow, jobName);
        expect(job).not.toBe("");
        const sccacheSteps = extractStepBlocks(job, /uses:\s*mozilla-actions\/sccache-action/);
        expect(sccacheSteps.length, `${jobName} 缺少 mozilla-actions/sccache-action`).toBeGreaterThanOrEqual(1);
        expect(
          sccacheSteps[0],
          `${jobName} 的 sccache-action 必须由 vars.SCCACHE_BUCKET != '' 门控`
        ).toMatch(/if:\s*[^\n]*vars\.SCCACHE_BUCKET\s*!=\s*''/);
      }
    });

    it("存在早期镜像 job mirror-cli（仅依赖 build-cli，并行上传版本键 CLI 资产/sha256/归档清单，不写可变 latest 指针）", () => {
      const mirrorCli = extractJob(releaseWorkflow, "mirror-cli");
      expect(mirrorCli, "缺少 mirror-cli job").not.toBe("");

      const needs = extractNeeds(mirrorCli);
      expect(needs).toContain("build-cli");
      expect(needs).not.toContain("build-and-release");

      const checkoutSteps = extractStepBlocks(mirrorCli, /uses:\s*actions\/checkout@v4/);
      expect(checkoutSteps.length).toBeGreaterThanOrEqual(1);
      expect(checkoutSteps[0]).toContain("ref: ${{ github.event.inputs.tag || github.ref }}");

      expect(mirrorCli).toContain("scripts/build-cli-manifest.mjs");
      expect(mirrorCli).toMatch(/\.sha256/);
      expect(mirrorCli).toMatch(/manifests\/pony-cli-\$\{?cli_ver\}?\.json/);
      expect(mirrorCli).toMatch(/content-length|verify_public_object/i);

      // 并行上传特征（后台作业 & + wait，或 xargs -P）
      expect(mirrorCli).toMatch(/xargs\s+-P|&\s*\n[\s\S]*?\bwait\b/);

      // 严禁上传或覆盖可变 latest.json / pony-cli-latest.json（S3 目标键检查）
      const activeMirror = stripComments(mirrorCli);
      expect(activeMirror).not.toMatch(/upload\s+[^\n]*\s+(?:latest\.json|pony-cli-latest\.json)(?:\s|$)/);
      expect(activeMirror).not.toMatch(/s3\s+cp\s+[^\n]*\/(?:latest\.json|pony-cli-latest\.json)["']?(?:\s|$)/);
      expect(activeMirror).not.toMatch(/s3:\/\/\$\{?MIRROR_BUCKET\}?\/(?:latest\.json|pony-cli-latest\.json)/);
    });

    it("publish-cli 同时依赖 build-and-release、build-cli、mirror-cli 与 frontend-check", () => {
      const publishCli = extractJob(releaseWorkflow, "publish-cli");
      expect(publishCli).not.toBe("");
      const needs = extractNeeds(publishCli);
      for (const req of ["build-and-release", "build-cli", "mirror-cli", "frontend-check"]) {
        expect(needs, `publish-cli.needs 缺少 ${req}`).toContain(req);
      }

      const publishRelease = extractJob(releaseWorkflow, "publish-release");
      expect(extractNeeds(publishRelease)).toEqual(["build-and-release", "publish-cli", "frontend-check"]);
    });

    it("publish-release 不再重传 pony-tui_* 至 MinIO，桌面上传/校验并行，且保留 CLI 资产公网回验与 manifest 回滚", () => {
      const publishRelease = extractJob(releaseWorkflow, "publish-release");
      expect(publishRelease).not.toBe("");
      const active = stripComments(publishRelease);

      // 不应把 pony-tui_* 再上传到 MinIO
      expect(active).toMatch(/pony-tui_/);
      expect(active).toMatch(/case\s+"\$name"\s+in[\s\S]*pony-tui_\*|if\s+.*pony-tui_.*continue/s);

      // 并行上传桌面资产 / 并行公网回验
      expect(active).toMatch(/xargs\s+-P|&\s*\n[\s\S]*?\bwait\b/);

      // 仍须在翻新 latest 指针前对 pony-cli-latest.json 声明的每个资产执行 verify_public_object
      const verifyCliIdx = active.indexOf('verify_public_object "$asset" "$declared_size"');
      const uploadLatestIdx = active.indexOf("latest.json application/json");
      expect(verifyCliIdx).toBeGreaterThanOrEqual(0);
      expect(uploadLatestIdx).toBeGreaterThan(verifyCliIdx);

      // 保留 rollback_manifests
      expect(active).toContain("rollback_manifests()");
      expect(active).toContain("rollback_manifests");
    });
  });

  describe("4. .github/workflows/ci.yml", () => {
    it("verify-linux 与 verify-win 各仅保留 1 个 rust-cache（v1-rust-verify，覆盖 check/clippy/test 三个槽位）", () => {
      for (const jobName of ["verify-linux", "verify-win"] as const) {
        const job = extractJob(ciWorkflow, jobName);
        expect(job).not.toBe("");
        const caches = extractStepBlocks(job, /uses:\s*Swatinem\/rust-cache@v2/);
        expect(caches.length, `${jobName} 应合并为 1 个 Swatinem/rust-cache@v2 步骤`).toBe(1);
        expect(caches[0]).toMatch(/prefix-key:\s*v1-rust-verify\s*$/m);
        expect(caches[0]).toContain("target-check");
        expect(caches[0]).toContain("target-check-clippy");
        expect(caches[0]).toContain("target-test");
      }
    });

    it("verify-macos 仅保留 1 个 rust-cache（v1-rust-verify，覆盖 target-check 与 target-check-clippy）", () => {
      const job = extractJob(ciWorkflow, "verify-macos");
      expect(job).not.toBe("");
      const caches = extractStepBlocks(job, /uses:\s*Swatinem\/rust-cache@v2/);
      expect(caches.length).toBe(1);
      expect(caches[0]).toMatch(/prefix-key:\s*v1-rust-verify\s*$/m);
      expect(caches[0]).toContain("target-check");
      expect(caches[0]).toContain("target-check-clippy");
    });
  });

  describe("5. .github/workflows/nightly-regression.yml", () => {
    it("包含 warm-release-cache job（仅 main + schedule/workflow_dispatch），预热 v1-rust-release 与 v1-rust-release-cli", () => {
      const warmJob = extractJob(nightlyWorkflow, "warm-release-cache");
      expect(warmJob, "nightly-regression.yml 缺少 warm-release-cache job").not.toBe("");
      expect(warmJob).toMatch(/if:\s*[^\n]*github\.ref\s*==\s*'refs\/heads\/main'/);
      expect(warmJob).toMatch(/if:\s*[^\n]*schedule/);
      expect(warmJob).toMatch(/if:\s*[^\n]*workflow_dispatch/);
      expect(warmJob).toContain("v1-rust-release");
      expect(warmJob).toContain("v1-rust-release-cli");
      expect(warmJob).toMatch(/windows-latest/i);
      expect(warmJob).toMatch(/ubuntu-latest/i);
      expect(warmJob).toMatch(/ubuntu-24\.04-arm|arm64|aarch64/i);
    });
  });
});

/**
 * [RED DEGRADED: STATIC-ONLY]
 *
 * release.yml 发布流程静态前置断言（OPS/Infra 红相，契约矩阵 §6）。
 * 读取 .github/workflows/release.yml 原文（fs.readFileSync，不做任何执行），
 * 红相期（workflow 仍为旧版硬编码）以下断言全部必然 FAIL：
 *   1) 旧版仍含硬编码 `--notes "Automated signed release ...`（现第 111 行）→ 断言 1 FAIL；
 *   2) 旧版不含 scripts/release-notes.mjs 调用与 --notes-file → 断言 2/3 FAIL；
 *   3) 旧版 latest.json 组装段 notes 硬编码空串 ""（现第 145 行）→ 断言 4 FAIL。
 * 绿相（Executor 按矩阵 §6 接线后）本文件断言转为全绿，无需修改。
 * L3 视角 C 审查修订（review-release-notes-cli.json）：① §6.3 断言改为匹配
 * 契约规范式 `(Get-Content <path> -Raw)`（-Raw 前有空格、后有 `)`）；② 增加
 * Generate 步骤参数完整性断言（--repo-root / --to / --out）；③ 增加 §6.4
 * 同一真源断言（--out / --notes-file / Get-Content 三处路径一致）；④ 增加
 * checkout fetch-depth: 0 全量历史前置条件断言。
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";

// vitest 在 jsdom 环境下会改写 import.meta.url（非 file: scheme），故用 process.cwd()
// （vitest run 从仓库根启动，cwd === 仓库根）解析 workflow 路径。
const workflowPath = join(process.cwd(), ".github", "workflows", "release.yml");
const workflow = readFileSync(workflowPath, "utf8");

describe("[RED DEGRADED: STATIC-ONLY] release.yml 发布流程接线（契约矩阵 §6，红相期必 FAIL）", () => {
  it("不再包含硬编码 `--notes \"Automated signed release` 字符串（矩阵 §6.2）", () => {
    expect(workflow).not.toContain('--notes "Automated signed release');
  });

  it("包含对 scripts/release-notes.mjs 的调用（矩阵 §6.1）", () => {
    expect(workflow).toMatch(/scripts\/release-notes\.mjs/);
  });

  it("Generate 步骤参数完整：--repo-root / --to / --out 齐备（矩阵 §6.1，L3-C 补强）", () => {
    // 匹配 generate 步骤 run 行：node scripts/release-notes.mjs --repo-root <dir> --to <tag> --out <file>
    expect(workflow).toMatch(
      /node scripts\/release-notes\.mjs[^\n]*--repo-root[^\n]*--to[^\n]*--out[^\n]*/
    );
  });

  it("gh release create 使用 --notes-file 参数传 notes 文件（矩阵 §6.2）", () => {
    expect(workflow).toContain("--notes-file");
  });

  it("latest.json 组装段的 notes 字段从生成文件全文读取（规范式 (Get-Content <path> -Raw)），而非空串字面量（矩阵 §6.3，L3-C 修订）", () => {
    // 契约规范式：$manifest.notes = (Get-Content <notesFile> -Raw)
    // （-Raw 前有空格、后有 `)`）；L3-C 审查：旧正则耦合贴附写法 `)-Raw)`。
    expect(workflow).toMatch(/\$manifest\.notes\s*=\s*\(Get-Content[^\n]* -Raw\)/);
    expect(workflow).not.toMatch(/notes\s*=\s*""/);
  });

  it("§6.4 同一真源：--out 路径、--notes-file 路径、latest.json Get-Content 路径三处一致（L3-C 补强）", () => {
    const outPath =
      workflow.match(/release-notes\.mjs[^\n]*--out\s+"([^"]+)"/)?.[1] ?? "";
    const notesFilePath = workflow.match(/--notes-file\s+"([^"]+)"/)?.[1] ?? "";
    const contentPath =
      workflow.match(/\$manifest\.notes\s*=\s*\(Get-Content\s+"([^"]+)"\s*-Raw\)/)?.[1] ?? "";
    expect(outPath).not.toBe("");
    expect(notesFilePath).not.toBe("");
    expect(contentPath).not.toBe("");
    expect(outPath).toBe(notesFilePath);
    expect(notesFilePath).toBe(contentPath);
  });

  it("build-and-release 的 checkout 步骤配置 fetch-depth: 0（全量历史前置条件，L3-C 补强）", () => {
    const lines = workflow.split("\n");
    const jobIdx = lines.findIndex((l) => /^  build-and-release:\s*$/.test(l));
    expect(jobIdx).toBeGreaterThanOrEqual(0);
    const relCheckoutOffset = lines.slice(jobIdx).findIndex((l) => /uses:\s*actions\/checkout@v4/.test(l));
    expect(relCheckoutOffset).toBeGreaterThanOrEqual(0);
    const checkoutIdx = jobIdx + relCheckoutOffset;
    // checkout 步骤的 with 块（其后 ~15 行内）须含 fetch-depth: 0
    const withBlock = lines.slice(checkoutIdx, checkoutIdx + 15);
    expect(withBlock.some((l) => /^\s*fetch-depth:\s*0\s*$/.test(l))).toBe(true);
  });

  it("包含企业微信发版通知步骤且挂载 node scripts/send-wecom-notification.mjs", () => {
    expect(workflow).toMatch(/node scripts\/send-wecom-notification\.mjs/);
    expect(workflow).toMatch(/WX_WORK_EXTERNAL_API_URL/);
    expect(workflow).toMatch(/WX_WORK_EXTERNAL_API_KEY/);
  });

  it("preflight 服务端校验 tag 指向的提交位于 origin/main 历史上", () => {
    expect(workflow).toMatch(/git merge-base --is-ancestor HEAD origin\/main/);
  });

  it("双端原子公开：build-and-release 不提前 --draft=false，由 publish-release 汇总桌面与 CLI 后统一公开，notify 依赖 publish-release", () => {
    const buildIdx = workflow.indexOf("  build-and-release:");
    const buildCliIdx = workflow.indexOf("  build-cli:");
    const publishRelIdx = workflow.indexOf("  publish-release:");
    const notifyIdx = workflow.indexOf("  notify:");
    expect(buildIdx).toBeGreaterThanOrEqual(0);
    expect(buildCliIdx).toBeGreaterThan(buildIdx);
    expect(publishRelIdx).toBeGreaterThan(buildCliIdx);
    expect(notifyIdx).toBeGreaterThan(publishRelIdx);

    const buildSection = workflow.slice(buildIdx, buildCliIdx);
    const publishRelSection = workflow.slice(publishRelIdx, notifyIdx);
    const notifySection = workflow.slice(notifyIdx);

    expect(buildSection).not.toContain("--draft=false");
    expect(publishRelSection).toContain("needs: [build-and-release, publish-cli, frontend-check]");
    expect(publishRelSection).toContain("--draft=false");
    expect(publishRelSection).toContain("--latest");
    expect(notifySection).toContain("needs: [publish-release]");
  });

  it("preflight 的 checkout 步骤配置 fetch-depth: 0 且显式拉取 origin/main refspec", () => {
    const lines = workflow.split("\n");
    const preIdx = lines.findIndex((l) => /^  preflight:\s*$/.test(l));
    expect(preIdx).toBeGreaterThanOrEqual(0);
    const coOffset = lines.slice(preIdx).findIndex((l) => /uses:\s*actions\/checkout@v4/.test(l));
    expect(coOffset).toBeGreaterThanOrEqual(0);
    const withBlock = lines.slice(preIdx + coOffset, preIdx + coOffset + 15);
    expect(withBlock.some((l) => /^\s*fetch-depth:\s*0\s*$/.test(l))).toBe(true);
    expect(workflow).toContain("git fetch --no-tags origin +refs/heads/main:refs/remotes/origin/main --quiet");
  });

  it("Windows 桌面构建通过 tauri.cmd 透传 -- --locked，规避 pwsh 下 npx.ps1 剥离 --", () => {
    expect(workflow).toContain(".\\node_modules\\.bin\\tauri.cmd build --bundles nsis -- --locked");
    expect(workflow).not.toContain("npx tauri build --bundles nsis -- --locked");
  });

  it("publish-release 显式声明 contents: write 与 GH_REPO/--repo，单次原子 --draft=false --latest 并校验 releases/latest", () => {
    const publishRelIdx = workflow.indexOf("  publish-release:");
    const notifyIdx = workflow.indexOf("  notify:");
    const section = workflow.slice(publishRelIdx, notifyIdx);
    expect(section).toMatch(/permissions:\s*\n\s*contents:\s*write/);
    expect(section).toContain("GH_REPO: ${{ github.repository }}");
    expect(section).toContain('gh release edit "$tag" --repo "$repo" --draft=false --latest');
    expect(section).toContain("repos/$repo/releases/latest");
  });

  /**
   * 2026-12-03 v0.1.208 首发事故的回归断言（ADR 2026-12-03-release-dispatch-and-draft-visibility）：
   * run 46926073442 的 build-and-release 在「草稿已建成」之后仍然抛
   * `created draft release v0.1.208 but it never appeared in releases list (45s)`，
   * 因为状态断言依赖 `releases?per_page=100` 列表（对草稿有可见性延迟），而 run 随后僵死在 queued
   * 且 cancel/rerun 双双被 GitHub 拒绝（409/403）—— tag 不可变，唯一出口是 workflow_dispatch。
   */
  describe("发布重放与草稿可见性（v0.1.208 事故回归）", () => {
    it("workflow 支持 workflow_dispatch 且输入 tag，避免唯一出口被 tag 不可变性堵死", () => {
      const parsed = workflow.match(/^on:\n([\s\S]*?)\npermissions:/m)?.[1] ?? "";
      expect(parsed).toMatch(/workflow_dispatch:/);
      expect(parsed).toMatch(/tag:/);
      expect(parsed).toMatch(/required:\s*true/);
    });

    it("tag 真源统一为 workflow 级 PONY_RELEASE_TAG，脚本不再直接读 GITHUB_REF_NAME", () => {
      expect(workflow).toMatch(/^env:\n\s+PONY_RELEASE_TAG: \$\{\{ github\.event\.inputs\.tag \|\| github\.ref_name \}\}/m);
      // 脚本体内（run: | 之下）不得再出现裸的 $GITHUB_REF_NAME / $env:GITHUB_REF_NAME 取值
      const scriptBody = workflow
        .split("\n")
        .filter((l) => !l.trimStart().startsWith("#"))
        .join("\n");
      expect(scriptBody).not.toMatch(/\$env:GITHUB_REF_NAME/);
      expect(scriptBody).not.toMatch(/\$(?!env:)GITHUB_REF_NAME/);
    });

    it("workflow 级 env 不得声明 RELEASE_TAG（会污染 send-wecom-notification 的 vitest 子进程）", () => {
      // scripts/send-wecom-notification.mjs 优先读 process.env.RELEASE_TAG；
      // 若 workflow 级 env 也叫这个名字，vitest 子进程会继承它，导致
      // send-wecom-notification.spec.ts 里用 argv 传的 v0.9.9 被覆盖而红（v0.1.208 重放实测）。
      const topLevelEnv = workflow.match(/^env:\n((?:\s{2,}.*\n)+)/m)?.[1] ?? "";
      expect(topLevelEnv).not.toMatch(/^\s+RELEASE_TAG:/m);
      // 运行时契约仍在 notify 步骤内显式映射，保证脚本拿到 tag。
      expect(workflow).toContain("RELEASE_TAG: ${{ env.PONY_RELEASE_TAG }}");
    });

    it("并发组按 tag 串行（push 与 dispatch 必须落在同一组）", () => {
      expect(workflow).toContain("group: release-${{ github.event.inputs.tag || github.ref_name }}");
    });

    it("dispatch 的 checkout 显式切到目标 tag，不会构建 main 尖端", () => {
      // 构建/校验类 job 必须切 tag；notify 只跑通知脚本、不碰源码，故豁免。
      const jobNames = ["preflight", "build-and-release", "build-cli", "publish-cli"];
      const starts = jobNames.map((j) => workflow.indexOf(`  ${j}:`));
      expect(starts.every((i) => i >= 0)).toBe(true);
      for (let k = 0; k < jobNames.length; k++) {
        const end = k + 1 < jobNames.length ? starts[k + 1] : workflow.length;
        const section = workflow.slice(starts[k], end);
        expect(section, `${jobNames[k]} 的 checkout 未切到目标 tag`).toContain(
          "ref: ${{ github.event.inputs.tag || github.ref }}"
        );
      }
    });

    it("草稿 release 的状态断言走 by-id / gh release view，不再依赖 releases 列表可见性", () => {
      const buildIdx = workflow.indexOf("  build-and-release:");
      const buildCliIdx = workflow.indexOf("  build-cli:");
      const section = workflow.slice(buildIdx, buildCliIdx);
      expect(section).not.toMatch(/releases\?per_page=100/);
      expect(section).toContain("Get-ReleaseById");
      expect(section).toContain('gh release view "$Tag" --repo "$Repo"');
      // 幂等重跑仍复用已有 release；创建后按 id 收口
      expect(section).toContain("$relId = $rel.databaseId");
    });

    it("草稿探测有 >=180s 的退避预算，而非旧的 45s 硬超时文案", () => {
      const buildIdx = workflow.indexOf("  build-and-release:");
      const buildCliIdx = workflow.indexOf("  build-cli:");
      const section = workflow.slice(buildIdx, buildCliIdx);
      expect(section).not.toContain("never appeared in releases list (45s)");
      expect(section).toMatch(/within 180s/);
    });

    it("dispatch 输入 tag 必须真实存在于 origin 且形如 vX.Y.Z（fail-closed）", () => {
      expect(workflow).toContain("if: github.event_name == 'workflow_dispatch'");
      expect(workflow).toContain('git ls-remote --tags --exit-code origin "refs/tags/$tag"');
      expect(workflow).toMatch(/grep -qE '\^v\[0-9\]\+\\\.\[0-9\]\+\\\.\[0-9\]\+\$'/);
    });
  });
});

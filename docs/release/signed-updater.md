# Pony Agent 签名桌面更新 · 发布运行手册（release-owner gate）

状态：**生效（ACTIVE）**。真实密钥已生成并配置于 CI secrets，endpoint 已启用，release workflow 已多轮运行（v0.1.96/v0.1.97 曾因 manifest 引用本地资产名导致"签名更新安装失败"，2026-10-04 修复线上 manifest 与 workflow，见 §4 manifest 契约）。

## 1. 信任锚（固定，运行时不接受环境覆盖）

- endpoints（按优先级顺序：MinIO 镜像首选，GitHub Releases 兜底）：
  1. `https://s3.ponyjob.top/pony-agent/latest.json`
  2. `https://github.com/lanhui100/pony-agent/releases/latest/download/latest.json`
- 公钥：由发布方生成（见 §2），`pubkey` 值写入 `src-tauri/tauri.conf.json` 的 `plugins.updater.pubkey`，随启用提交进入仓库。
- 私钥：**永不入库、不入 bundle、不入日志**。仅存在于生成者的安全存储与 CI secrets。

## 2. 密钥生成与保管（发布方执行）

在本地（有安全存储的机器）执行：

```powershell
npx --no-install tauri signer generate --ci -w .\tauri-signing.key
# 生成 tauri-signing.key（私钥）+ 屏幕输出公钥（PUBLIC KEY / minisign public key 字符串）
```

- 私钥文件与密码立即移入密码管理器 / Windows Credential Manager，删除工作区副本。
- 屏幕输出的公钥字符串交给开发侧写入 `tauri.conf.json`（仅公钥入库）。
- CI secrets（GitHub 仓库 Settings → Secrets and variables → Actions）：
  - `TAURI_SIGNING_PRIVATE_KEY`：私钥内容
  - `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`：私钥口令
  - `MINIO_S3_ACCESS_KEY` / `MINIO_S3_SECRET_KEY`：MinIO `pony-agent` 桶最小权限读写凭据
  - secrets 缺失时 release workflow 必须 **hard fail**（不允许无签名产物或跳过 MinIO 镜像同步）。

## 3. 启用改动（拿到公钥后由开发侧落地，一次提交）

1. `src-tauri/tauri.conf.json`：
   - `plugins.updater`: `{ "endpoints": ["https://github.com/lanhui100/pony-agent/releases/latest/download/latest.json"], "pubkey": "<真实公钥>" }`
   - `bundle.createUpdaterArtifacts: true`
2. `src/lib/tauri-updater.ts`：`SIGNED_UPDATER_ENABLED = true`（注释保留发布 gate 说明）。
3. 重新生成 capability schemas（`npm run schemas:normalize`），跑 `npm run version:check` / typecheck / vitest / build / cargo check。
4. 更新 ADR 0019 事实、任务卡 release gate 勾选、会话日志。

## 4. 发布流程（每次发版）

1. 按项目惯例 bump 版本（`npm run version:patch` 或等价），四处版本同步 + `.version.json`。
2. 提交并 push 到 `main`；随后 push 匹配 tag（`vX.Y.Z`）。
3. `.github/workflows/release.yml` 触发（见 §5）：
   - 校验：tag == 四处版本、version:check、typecheck、vitest、cargo check。
   - 构建：Windows x64 NSIS bundle + updater artifacts（setup.exe + .sig）。
   - 上传：draft release → 先上传安装器 + .sig + CLI 二进制。
   - 组装 latest.json：**上传后**用 `gh api` 查询 release 上真实存在的资产名（GitHub 会上传时规范化文件名：空格 → 点，本地名 `Pony Agent_...` 在 release 上实际为 `Pony.Agent_...`），manifest 的 `url` 只引用真实资产名 → 上传 GitHub 版 `latest.json` → 在 `publish-release` 公开前同步全部桌面/CLI 制品到 MinIO `https://s3.ponyjob.top/pony-agent/`（桌面端 `latest.json` URL 改写为 MinIO 前缀，另传 `pony-cli-latest.json`、`manifests/pony-cli-<ver>.json` 与独立版本化更新说明 `notes/pony-cli-<ver>.md`，**不改动 `pony-cli-latest.json` schema** 以保持旧版 `install.sh` 严格顶层白名单兼容），公网 `curl` HEAD 回验每个上传对象的 HTTP 200、字节数及版本/URL 前缀一致后再原子公开 GitHub Release。
   - 任一步失败 → 删除 draft release、job fail；不产生半成品 manifest。
4. 失败重放（tag 已推送但流水线未完成）：tag 不可变（`git-guard` 拦删除/改写），
   因此**只能**用 dispatch 重跑，不要「删 tag 再推」：
   `gh workflow run release-signed-updater --ref main -f tag=vX.Y.Z`。
   preflight 会校验该 tag 形如 `vX.Y.Z` 且确实存在于 origin，并要求其提交在 `origin/main` 历史上；
   重复执行是幂等的（草稿已存在则复用并同步 notes，资产 `--clobber`）。
   见 ADR `2026-12-03-release-dispatch-and-draft-visibility`。

### manifest（latest.json）契约

```json
{
  "version": "0.1.95",
  "surface": "desktop",
  "notes": "release notes（可空字符串）",
  "pub_date": "2026-10-02T17:00:00Z",
  "platforms": {
    "windows-x86_64": {
      "signature": "<minisign signature base64，来自产物 .sig>",
      "url": "https://github.com/lanhui100/pony-agent/releases/download/v0.1.95/pony-agent_0.1.95_x64-setup.exe"
    }
  }
}
```

- `signature` 必须与产物 `*.sig` 完全一致（workflow 内做字节比对，防止手抄漂移）。
- `notes`：桌面端 `latest.json` 的 `notes` 字段与 GitHub Release `body` 由 `src/lib/update-check.ts` 剥离 ANSI/控制字符并按分组解析为纯文本数组，`ConfigGeneralSection.vue` 仅使用 Vue 模板插值渲染（严禁 `v-html`）；CLI 侧通过独立文件 `notes/pony-cli-<ver>.md`（MinIO 首选，3s 超时 / 64 KiB 上限 / 失败静默降级）或 GitHub Release `body`（兜底）拉取，终端展示前剥离 ANSI 与控制字符。
- `surface`：桌面端 `latest.json` 固定为 `"desktop"`；CLI 清单 `pony-cli-latest.json` 顶层由 `scripts/build-cli-manifest.mjs` 写入 `"surface": "cli"`。两块清单因此可在当前运行面维度上区分；老清单缺该字段时消费侧兼容放行，出现非本端取值即 fail-closed（Rust `parse_cli_manifest`、`install.sh`、`install.ps1` 与发布后验证 gate 均校验）。
- `url` 使用静态 `releases/download/<tag>/<asset>` 形式，资产名必须是 **release 上真实存在的上传后名称**：
  GitHub 上传 release 资产时会规范化文件名（空格 → 点），本地构建名含空格的（如 `Pony Agent_0.1.97_x64-setup.exe`）上传后变成 `Pony.Agent_0.1.97_x64-setup.exe`。**严禁**用本地构建名拼 URL——否则 updater 下载 404，客户端表现为"签名更新安装失败，请稍后重试。"（2026-10-04 v0.1.96/0.1.97 线上事故即因此，修复见同次提交的 release.yml）。

## 5. release workflow（.github/workflows/release.yml）

见仓库内该文件草案。要点：

- 触发：`push` tag `v*`，以及 `workflow_dispatch`（输入 `tag`，只接受既有 `vX.Y.Z` tag，用于失败重放）；`permissions: contents: write`（仅该 job 需要），`pull-requests: read`。
- tag 真源为 workflow 级 `env.PONY_RELEASE_TAG`（dispatch 时取 `inputs.tag`），脚本内一律用它，不要直接读 `GITHUB_REF_NAME`（dispatch 下那是分支名）。
- secrets 缺失即 fail；签名失败（tauri build 报错）即 fail。
- latest.json 组装前先上传安装器/.sig/CLI，随后用 `gh api` 取**上传后的真实资产名**拼 URL；组装后 gate 校验 URL 引用的资产确实存在；发布后对 manifest URL 做 HEAD 校验（200 才放行）。
- 当前草案覆盖 Windows x64；macOS/Linux 目标与 notarization 属后续扩展，未启用前 UI 仍不展示安装按钮（平台矩阵见 PA-103 design）。

## 6. 发布后 smoke（必须留证据）

- 已安装旧版 → 手动安装器引导（预 updater 二进制无法自举，首个版本需用户手动下载安装）。
- 新版本内点"立即升级"：下载→验签→安装→重启；记录前后版本号。
- 篡改/错误 key 负向：改 latest.json 或替换 artifact 后点升级必须失败且不重启。
- 断网/部分下载：失败文案安全、无 relaunch、候选清除。
- 用户数据保留：升级前后工作区/会话数据不变。
- 崩溃/断电恢复：安装中断后下次启动不损坏。

## 7. 回滚 / 撤下 / key rotation

- 回滚：不发"降级" manifest（客户端拒绝非递增版本）；撤下即删除/替换 GitHub release 的 latest.json 与资产，旧客户端保持 fail-closed。
- key rotation：公钥烧进旧二进制，轮换需发布新版引导 + 双公钥过渡协议（当前不支持，属未来决策）；私钥泄露立即撤下 latest.json、发布含新公钥的新版并引导手动升级。
- 日志：CI 与客户端日志不得含私钥/口令/凭据；CI 日志打码 secret。

## 8. 启用检查清单（完成即 gate 通过）

- [ ] 私钥已生成并仅存于安全处；CI secrets 已配置
- [ ] 公钥已写入 `tauri.conf.json`；`SIGNED_UPDATER_ENABLED=true`；createUpdaterArtifacts 开启
- [ ] 全部门禁绿；schemas 重新生成
- [ ] release.yml 就绪；一次 tag 全流程跑通并上传资产
- [ ] smoke 正/负向证据留档（§6）
- [ ] ADR 0019 / 任务卡 / 会话日志更新；OpenSpec tasks release gate 勾选

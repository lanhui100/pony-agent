# Agent Note: MinIO 首选发布镜像与 GitHub 兜底更新链路

Status: implemented

## Problem

`pony update`（CLI 自更新）、TUI `/update`、桌面端签名更新（`tauri-plugin-updater`）以及一键安装脚本此前全部以 GitHub 作为唯一或首选更新源：

1. 国内或未配置代理的网络环境下访问 `api.github.com` 与 `github.com/releases/download` 频繁超时，导致 `pony update` 在 `discover` 阶段即以 `code=network` 失败；
2. 桌面端 `src-tauri/tauri.conf.json` 的 `plugins.updater.endpoints` 仅有 GitHub 一条地址（10s 超时），超时后被前端统一映射为“签名更新检查失败，请稍后重试”，即使公私钥完全匹配也无法检查或安装更新；
3. 桌面端版本检测与 TUI `/update` 虽保留了历史 `s3.local.ponyjob.top/pony-agent-releases/latest.json` 回退代码，但该地址仅内网可达且 `.github/workflows/release.yml` 从未向 MinIO 同步过任何产物，导致该回退完全失效。

同生态的 `pony-speak` 已稳定运行「公网 MinIO（`https://s3.ponyjob.top/<bucket>/`）首选 + GitHub Releases 兜底」的发布与更新体系。本次将 `pony-agent` 的发布流水线、桌面端、CLI 与安装脚本统一对齐该方案（增量扩展既有 [2026-11-07-cli-self-update.md](../feature/2026-11-07-cli-self-update.md)、[2026-12-03-release-dispatch-and-draft-visibility.md](../process/2026-12-03-release-dispatch-and-draft-visibility.md) 与 [2026-12-17-windows-cli-self-update-and-install-scripts.md](../feature/2026-12-17-windows-cli-self-update-and-install-scripts.md) 的分发源策略，不改变既有签名、SHA256 与原子替换安全不变量）。

## Decision

1. **统一公网 MinIO 镜像入口与发布同步门禁（`.github/workflows/release.yml`）**：
   - 使用独立公开只读对象桶 `https://s3.ponyjob.top/pony-agent/`（仅开放 `s3:GetObject`，禁止列桶），CI 写入使用最小权限账号与仓库 Secrets（`MINIO_S3_ACCESS_KEY` / `MINIO_S3_SECRET_KEY`，`preflight` 缺失即 hard fail）。
   - 在 `publish-release` 公开 GitHub Draft Release 之前，新增 `Mirror release assets and manifests to MinIO` 步骤（沿用 `pony-speak` 验证过的 AWS CLI classic `s3transfer` 低并发 + 5 次重试配置，并用无缩进标准 INI 写入配置、对资产名做 `[A-Za-z0-9._-]` 白名单校验）：
     - 先上传全部版本键制品（桌面安装器、`.sig`、各平台 CLI 二进制及 `.sha256`）与按版本归档的 CLI 清单 `manifests/pony-cli-<ver>.json`；因 `workflow_dispatch` 允许对既有 tag 重放构建（非比特可复现），版本键对象统一使用短缓存 `Cache-Control: public, max-age=300, must-revalidate` 而非一年期 `immutable`；
     - 在翻新可变最新指针之前，对每个已上传对象逐一执行公网 HEAD 回验（断言 HTTP 200 且 `Content-Length` 严格等于本地字节数与清单声明大小），任一失败即 fail-closed 退出而不污染线上指针；
     - 改写桌面端 `latest.json` 的平台下载 URL 指向 `https://s3.ponyjob.top/pony-agent/`，备份既有线上清单后原子更新可变清单 `latest.json` 与 `pony-cli-latest.json`（`Cache-Control: public, max-age=0, must-revalidate`）；
     - 10×3s 带 `Cache-Control: no-cache` 轮询回验两个公网清单版本与下载前缀一致（失败则自动写回备份清单）后，再原子公开 GitHub Release（GitHub 侧保留指向 GitHub 下载地址的原始 `latest.json` 作兜底）。
2. **桌面端双源更新与后端单源拉取（`src-tauri/tauri.conf.json`、`src-tauri/src/commands/update.rs`、`crates/pony-agent-core/src/agent/updater.rs`、`src/lib/update-check.ts`）**：
   - `plugins.updater.endpoints` 按优先级配置为 `["https://s3.ponyjob.top/pony-agent/latest.json", "https://github.com/lanhui100/pony-agent/releases/latest/download/latest.json"]`，由 Tauri updater 原生按序尝试与回退。
   - 新增 Tauri 命令 `fetch_latest_release_manifest`（薄壳读取 `plugins.updater.endpoints`，网络 I/O 落于 `crates/pony-agent-core/src/agent/updater.rs::fetch_release_manifest_from_endpoints`，保持 `src-tauri` 零 `reqwest` 依赖的分层约束），按序带重试拉取 `latest.json` 原文，消除 WebView CORS 差异；非 Tauri（Web/测试）环境同样按「MinIO 首选 → GitHub 兜底」执行 `fetch`。
   - 同步将 `s3.ponyjob.top` 纳入 CSP `connect-src`、`src-tauri/src/platform.rs::ALLOWED_OPEN_HOSTS`、`src/lib/markdown.ts::ALLOWED_EXTERNAL_HOSTS` 与 `AGENTS.md` §2。
3. **CLI 自更新、TUI `/update` 与一键安装脚本（`crates/pony-agent-core/src/agent/updater.rs`、`scripts/install.sh`、`scripts/install.ps1`）**：
   - `PRODUCTION_ALLOWED_HOSTS` 增加 `s3.ponyjob.top`；新增 `DEFAULT_UPDATE_MIRROR_BASE = "https://s3.ponyjob.top/pony-agent"`（可由 `PONY_UPDATE_MIRROR_BASE` 覆盖或设 `off` 跳过）。
   - `pony update` 默认首选 MinIO 读取 `pony-cli-latest.json`（`--pin <ver>` 优先查 `manifests/pony-cli-<ver>.json`），资产从同镜像基址下载；镜像不可达或未命中时自动降级到 GitHub Releases API 扫描。当用户显式覆盖 `PONY_UPDATE_REPO` 或 `PONY_UPDATE_API_BASE` 而未设 `PONY_UPDATE_MIRROR_BASE` 时，不自动串用官方镜像。
   - TUI `/update`（`perform_release_check`）与 `scripts/install.sh` / `scripts/install.ps1` 同步改为 MinIO 首选、GitHub 兜底。

## Alternatives considered

1. **继续仅用 GitHub 并要求用户自行配置 `HTTPS_PROXY`**：对无代理或企业网络用户不友好，桌面端 Tauri updater 与 CLI 仍会大面积超时，且无法与 `pony-speak` 保持一致的交付体验，故否决。
2. **用 GitHub 第三方加速代理（如 `ghproxy` 等公共中转）替代自建 MinIO**：引入不受控第三方中间人，存在稳定性与供应链篡改风险；而自建 `s3.ponyjob.top` 已承载 `pony-speak` / `pony-vesper` / `pony-proxy`，且受客户端 minisign 签名 / SHA256 强校验保护，可控性远高于公共代理，故否决。
3. **桌面端前端直接 `fetch` MinIO + GitHub 而不新增 Rust 拉取命令**：GitHub Release 静态资产不返回 CORS 头（WebView 只能打受限的 `api.github.com` 而不是 `latest.json`），且无法与 `tauri.conf.json` 的 `plugins.updater.endpoints` 共享单一真源；通过 Rust 薄壳委托 core 拉取与 `pony-speak` 对齐且维护面更小，故否决。
4. **完全移除 GitHub 兜底只保留 MinIO**：一旦自建对象存储或公网入口维护不可用，所有客户端将完全断更；保留 GitHub 作为第二顺序兜底几乎无额外维护成本却能提供异地冗余，故否决。

## Consequences

- 国内无代理网络下，`pony update`、TUI `/update`、桌面端检查与签名安装、以及一键安装脚本均可直接命中 `https://s3.ponyjob.top/pony-agent/`，不再因直连 GitHub 超时失败。
- 每次正式发版均要求 `MINIO_S3_ACCESS_KEY` / `MINIO_S3_SECRET_KEY` 就绪且 MinIO 公网回验通过，若 MinIO 故障将阻断发版（fail-closed，防止只发半边）；同步增加约 10–30s 的上传耗时。
- 桌面端公钥（minisign）保持端到端签名验真（MinIO 仅作为不可信分发载体）；CLI 侧（`pony update` / `install.sh` / `install.ps1`）使用清单内 `sha256` + `size` 强校验（当前未独立引入 minisign），因此 MinIO `pony-agent` 桶的写权限通过独立最小权限策略 `pony-agent-ci-rw` 严格限定仅 CI 账号可写、公网仅开放 `s3:GetObject`。

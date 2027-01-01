# Agent Note: 更新体验优化（CLI 默认静默与出错脱敏 debug + 跨端安全展示更新内容）

Status: implemented

## Problem

既有 `pony update` 与桌面端「软件更新」存在三类体验与安全短板：

1. **CLI 正常路径诊断噪声过重**：每次执行 `pony update` 都在 stderr 打印全部 `[pony-update] phase=...` 阶段日志，干扰用户阅读实际更新结果；但若彻底删除阶段日志，网络/代理/镜像故障时又缺乏现场排障轨迹。
2. **错误与诊断输出缺少凭据/查询串脱敏**：当用户通过代理、预签名 URL 或自定义 `PONY_UPDATE_MANIFEST_URL` 触发失败时，原始错误串可能携带 `userinfo`（`user:pass@`）、`query`（`X-Amz-Signature` / `token`）或本机用户名路径，用户复制报错反馈时存在信息泄露风险。
3. **跨端更新缺少更新内容展示**：CLI 与桌面端发现新版本或完成升级后只显示版本号，用户无法直观了解本版变更；而若直接向 `pony-cli-latest.json` 追加顶层 `notes` 字段，会触发旧版 `scripts/install.sh` 的严格顶层字段白名单拒绝。

## Decision

1. **CLI 阶段日志改为「默认静默缓冲 + 出错吐出脱敏 debug + `--verbose`/`-v` 实时输出」**：
   - 将 `crates/pony-agent-core/src/agent/updater.rs` 的脱敏、更新说明与单测拆分到 `updater/{sanitize,notes,tests}.rs` 子模块（同时保持文件规模满足 `size:check` 棘轮）。
   - `PhaseLogBuffer` 默认在内存中收集 `[pony-update] phase=...` 条目；正常完成时零输出；出错时在 stderr 统一输出 `诊断日志（debug）：` 及全部已记录阶段轨迹；显式传入 `--verbose` 或 `-v` 时实时输出到 stderr，不再重复打印失败块。
   - 新增 `sanitize_url_for_log`、`sanitize_error_text` 与 `sanitize_path_for_display`：对日志与错误链中的 URL 剥离 `userinfo`（替换为 `***@` 或移除）、`query` 与 `fragment`，并将用户主目录路径缩写为 `~`。
2. **CLI 更新内容走独立版本化对象，保持 `pony-cli-latest.json` schema 零变更**：
   - `.github/workflows/release.yml` 在同步 MinIO 镜像时，额外下载 `release-notes` artifact 并上传至 `notes/pony-cli-<ver>.md`（`text/markdown; charset=utf-8`，版本化不可变缓存），并纳入发布前公网 HEAD 200 与字节数回验；**绝不修改 `pony-cli-latest.json` 顶层字段**，确保旧版 `scripts/install.sh` 与 `install.ps1` 完全向后兼容。
   - `updater/notes.rs` 在 MinIO 路径以 3s 短超时 + 64 KiB 硬上限最佳努力拉取 `notes/pony-cli-<ver>.md`（复用既有白名单重定向客户端），失败静默返回 `None` 绝不阻断更新；GitHub 兜底路径直接复用 Release `body`。
   - 终端渲染前通过 `strip_ansi_and_control` 剥离 CSI/OSC/ESC 与控制字符；`format_release_notes_summary` 优先展示新功能/修复/性能，限条防刷屏；`--json` 收据在存在说明时附加 `release_notes` 字段。
3. **桌面端纯插值接入更新内容（禁止 `v-html`）**：
   - `src/types/update.ts` 新增 `ReleaseNotesSection` 与 `AppReleaseInfo.notes?: string | null`。
   - `src/lib/update-check.ts` 新增 `sanitizeReleaseNotes`（16,000 字符上限 + 剥离 ANSI/控制字符）与 `parseReleaseNotesSections`（分组归类、还原 Markdown 转义、剥离末尾短 SHA），兼容 MinIO `latest.json.notes`、GitHub `body` 与 `localStorage` 缓存防投毒清洗。
   - `src/components/config/ConfigGeneralSection.vue` 在发现新版本卡片内以纯 Vue 文本插值渲染分组列表，默认折叠至 6 项并提供展开/收起按钮，切换目标版本时自动重置折叠态。

## Alternatives considered

- **直接在 `pony-cli-latest.json` 新增顶层 `notes` 字段**：实现更省一次 HTTP 请求，但旧版 `scripts/install.sh` 对清单顶层字段做严格白名单校验，追加字段会导致线上旧安装脚本直接报错拒绝 → 落选。
- **桌面端使用 `marked` + `DOMPurify` + `v-html` 渲染更新日志**：可呈现更复杂的 Markdown 富文本，但更新说明来自远端网络与本地缓存（不可信输入），且项目明确要求更新卡片零 `v-html` 攻击面；纯文本分组插值已完全满足清晰阅读诉求且天然免疫 XSS → 落选。
- **默认彻底关闭 CLI 阶段日志，仅 `--verbose` 才记录**：虽然正常路径同样安静，但用户遇到网络/镜像故障时必须重跑一次 `--verbose` 才能拿到排障信息，且偶发故障难以复现；内存缓冲 + 出错自动脱敏吐出兼顾安静与一次可诊断 → 落选。

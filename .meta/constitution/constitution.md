# 项目工程宪章（Constitution）

本项目为 **Pony Agent**（Tauri v2 + Rust 桌面级智能体应用）。

## 核心不变量（Core Invariants）

1. **Rust 核心与前端渲染职责分离**：
   - 智能体状态流、调度引擎、工具执行沙箱、会话持久化与模型网络交互归属 `crates/pony-agent-core` 及 `src-tauri`。
   - 前端（Vue 3 / TypeScript）仅作为人机交互视图投影，模型流量一律不走前端 `fetch`。
2. **外部安全边界（Fail-Closed）**：
   - 桌面打开外部链接统一走 `src/lib/open-external-url.ts` 并在 Rust 端实施严格协议（HTTPS）与域名白名单，Windows 下强制使用 `ShellExecuteW`，禁止使用命令拼接或回退。
3. **版本四处同步与发版契约**：
   - `package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json`、`.version.json` 保持严格一致，由 CI 与本地脚本双重锁定。
4. **决策与执行先导（backlog-first）**：
   - 非平凡改动必须有 `.agents/notes/` 下的 ADR 决策记录（为什么/为什么不那样）。
   - 执行拆分与闭环记入 `backlog/log/<批次>.jsonl`（v3 批次日志）：`record` 立项 → `start` 声明 owner 与 touched_paths → `resolve` 写入证据。
   - 弃用或被替代的设计必须移入 `superseded/` 或 `archive/`。

<!-- sync-body -->

## 常载命约（Standing Orders）

1. 任何非平凡变更都要落为 `.agents/notes/` 下一条带 `## Alternatives considered` 的决策记录（程序与校准样例见 `.agents/skills/write-adr/SKILL.md`）。
2. 凡机械可查的承诺，配一条非零退出的命令；机器到不了的，显式标注「靠 review」。
3. 删除代码前先搜消费者；恢复条件立法，拒绝「以后可能用得上」式怀旧。
4. 每个事实一个家：文档治理规则的家是 `docs/AGENTS.md`（agent 自动加载），人读契约是 README；改行为/契约的那次提交同步更新对应文档。
5. 非平凡交付必须在 backlog 账本留痕（record / start / resolve；v3 记账即写本会话批次日志，随 PR 提交 `backlog/log/<批次>.jsonl`）；账本一致性与租约对账由 `backlog-gate`（lint + doctor + verify-archive）机械校验，证据成立性靠 review。
6. 编码前先读规范：动手改代码前先加载并遵循 `docs/AGENTS.md` 与 `docs/standards/`（工程/文档/spec 三份），而非留到提交前才自审；凡脚本可查的新规同提交配门禁（G.3）。

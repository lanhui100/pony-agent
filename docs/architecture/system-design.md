# Pony Agent 系统架构蓝图：单二进制 `pony` 入口与全平台分发

**状态**: 迭代中
**日期**: 2026-12-17
**架构负责人**: Team Lead
**关联版本/里程碑**: v0.1.184（core / CLI 版本线）

---

## 1. 目标与产品边界 (Scope & Non-Goals)

### 核心交付目标 (Goals)

- **G1 单一公开二进制**：`pony` 成为唯一对外 CLI/TUI 入口——无参数走交互 TUI，带参数/子命令走 CLI（无头单轮、REPL、运维子命令）；`ponycli` 兼容壳已于 P5（B1797495326833）退役并从仓库删除，仅保留单二进制 `pony`。
- **G2 全平台制品**：发布矩阵纳入 `windows-x86_64`，产出 `pony-tui_<ver>_windows-x86_64.exe` 与 Linux 制品同源装配进 `pony-cli-latest.json`，契约门禁三方对齐。
- **G3 一条命令安装与全平台自更新**：提供 `scripts/install.sh` 与 `scripts/install.ps1`，README 一行安装 + 给 Agent 的一句话安装文本；`pony update` 覆盖所有已发布平台（Windows 为运行中 exe 两段式 rename 替换，无需退出后 helper）。
- **G4 兼容壳有序退役（已执行，P5）**：P1~P4 验收通过后已迁移 CI 审查门禁（`pr-review` 改用 `pony`）、测试夹具（`pony_test_support::pony_bin`）、审计/安装/评测脚本对 `ponycli` 的依赖，并删除 `[[bin]] ponycli` 与薄壳 `main.rs`（B1797495326833）。

### 明确非目标 (Non-Goals)

- 不重构 `pony-agent-core` 的调度、会话、模型与工具实现；CLI/无头与 TUI 的既有 stdout 契约与退出码不变。
- 不移除任何运维能力（serve / acp-server / acp / plugin / node / sessions / config / models / init）。
- 不引入 npm / Scoop / winget / Homebrew 等额外分发渠道（首期仅 GitHub Releases 资产 + 安装脚本）。
- 不为 Windows 二进制做代码签名采购（沿用 NSIS 证书方案在后续阶段评估，不阻塞制品发布）。

---

## 2. 系统拓扑与模块契约 (Topology & Contracts)

### 系统拓扑

```text
用户终端 / 脚本 / CI
        │
        ▼
  pony (唯一公开 bin；ponycli 兼容壳已于 P5 退役)
        │                       │
        └──── 入口路由 (pony-tui) ├── TUI 动作 (version/help/doctor/resume/update/demo)
                    │
                    └── CLI 委托 ──▶ pony_cli::entry::run(program_name, args)
                                           │
                                           ▼
                              pony-agent-core / storage / provider / tools
发布链：release.yml → scripts/cli-platforms.mjs 矩阵 → build-cli-manifest.mjs（sha256/清单）
        → GitHub Release 资产 + pony-cli-latest.json → install.sh / install.ps1 / pony update
```

### 核心模块职责与边界

- **`crates/pony-tui`（`pony` bin 宿主）**：新增纯函数路由 `route_args`；无参数进入 TUI，既有 TUI 动作保持原语义，其余 argv 委托给 `pony_cli::entry::run`；单点安装可观测性引导（CLI 委托路径不重复安装）。
- **`crates/pony-cli`（纯 CLI 库）**：入口逻辑在库入口 `entry::run(program_name, args) -> i32`（返回退出码、不自退）；原 `ponycli` 薄壳 `main.rs` 与 `[[bin]]` 已于 P5 删除，由 `pony` 单二进制独占调用。`pony` 可见文本不再出现 `ponycli`。
- **`scripts/cli-platforms.mjs`（发布矩阵真值源）**：新增 `windows-x86_64` 平台与 `.exe` 资产命名规则；客户端词表与 workflow 由 `check-cli-release-contract.mjs` 对齐。
- **`crates/pony-agent-core::agent::updater`**：`pony update` 覆盖 TUI+CLI 单 exe；Windows 为运行中 exe 两段式 rename 替换（`.new-<pid>` → 旧件 rename `.prev-<pid>` → 新件入位；回验失败经 `.trash-<pid>` 回滚；崩溃/残留由 45 分钟陈旧清理先恢复后清理，P4）。
- **安装脚本**：`install.sh` / `install.ps1` 从清单选本平台资产、校验 sha256、原子安装到 PATH；不创建 `ponycli`。

---

## 3. 核心数据模型与状态流转 (Data & State)

### 核心实体/契约

- **入口路由状态**：`EntryRoute { Tui, TuiAction(CliAction), Cli }`，由 `route_args(args: &[String])` 纯函数产出，无副作用、可单测。
- **CLI 入口签名**：`pony_cli::entry::run(program_name: &str, args: &[String]) -> i32`；`pony` 传 `"pony"`，所有用法/版本/横幅文本按 `{prog}` 模板渲染（默认回落 `pony`）。
- **清单与资产**：`pony-cli-latest.json { schema: "pony-cli-manifest", version, platforms: { <platform>: { asset, sha256, size } } }`；资产名 `pony-tui_<ver>_<platform>[.exe]`。
- **兼容壳生命周期**：`active（P1~P4）→ retired（P5 已删除，B1797495326833）`。

### 关键状态机流转

- **入口路由**：`argv=[] → Tui`；`argv[0] ∈ {resume, update, --version, -V, --help, -h, --doctor, --demo-ask-user} → TuiAction(...)`；其余非空 argv → `Cli`。
- **更新状态流**：discover（清单）→ download → verify（sha256 + size）→ install（原子替换 / Windows 两段式 rename 替换）→ reverify（新二进制 `--version` 对齐，超时回滚）。

---

## 4. 关键技术选型与 ADR 索引 (Decisions)

| 领域 | 选型结果 | 核心考量 | 对应决策记录 (ADR) |
| :--- | :--- | :--- | :--- |
| 入口落点 | `pony-tui` 依赖 `pony-cli` 库，入口路由在 `pony-tui`；`ponycli` 薄壳已退役（P5） | 单二进制唯一入口；CI 审查改构建 `pony`；测试统一 `pony_test_support::pony_bin()` | [单二进制 pony 入口 ADR](../../.agents/notes/implemented/architecture/2026-12-17-single-binary-pony-entry-and-staged-retirement.md) / [退役 ADR](../../.agents/notes/implemented/architecture/2026-12-17-retire-ponycli-compat-shell.md) |
| 兼容壳形态 | 已退役：删除 `[[bin]] ponycli` 与 `src/main.rs`，`crates/pony-cli` 纯 lib | 双入口漂移风险与审查链额外构建消失 | [退役 ADR](../../.agents/notes/implemented/architecture/2026-12-17-retire-ponycli-compat-shell.md) |
| 发布矩阵 | 单资产 `pony`（`pony-tui_<ver>_<platform>[.exe]`）纳入 Windows | 与客户端词表/安装脚本/自更新单一真源对齐 | [CLI 发布平台矩阵](../../.agents/notes/implemented/process/2026-11-09-cli-release-platform-matrix.md)（P3 同批修订） |
| 自更新 | 单 exe 覆盖 TUI+CLI；Windows 运行中 exe 两段式 rename 替换（`.prev`/`.trash` + 陈旧清理先恢复） | 运行中 .exe 不能被覆盖但可 rename；回验失败走 trash 回滚；崩溃由清理恢复 | [CLI 自更新](../../.agents/notes/implemented/feature/2026-11-07-cli-self-update.md) + [Windows 自更新与安装脚本](../../.agents/notes/implemented/feature/2026-12-17-windows-cli-self-update-and-install-scripts.md) |

---

## 5. 任务分解映射 (Backlog Decomposition Map)

| 阶段 / 事项 ID | 任务名称 | 范围契约与交付标准 | 依赖关系 |
| :--- | :--- | :--- | :--- |
| **P1 (B1797495316281)** | 入口收敛：单二进制 `pony` 路由与 `pony-cli` 库入口 | `route_args` 路由矩阵 + `pony_cli::entry::run` 契约 + `ponycli` 壳输出等价；既有测试与门禁全绿；独立验收测试红→绿 | 无 |
| **P2 (B1797495326495)** | 文案与测试重锚 | 非 TTY/doctor 提示改向 `pony -p`；用法/版本标签按入口名渲染；重锚 UI 审计与测试断言 | 依赖 P1 |
| **P3 (B1797495326626)** | 发布面：Windows CLI/TUI 制品与 `.exe` 资产命名 | 发布矩阵纳入 `windows-x86_64`；清单/契约门禁/测试同步；ADR 0108 同步修订 | 无 |
| **P4 (B1797495326730)** | 一键安装与全平台自更新 | `install.sh`/`install.ps1` + README 一行安装 + Agent 一句话；Windows 替换策略与回验；可观测性声明同步 | 依赖 P1、P3 |
| **P5 (B1797495326833)** | `ponycli` 兼容壳退役（已完成：pony 唯一可执行入口） | 迁移 pr-review/CI/测试夹具/安装审计评测脚本后删除壳 bin 与注册表；残留引用扫描 + 对抗测试守门 | 依赖 P1、P2、P3、P4 |

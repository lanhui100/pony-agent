# Agent Note: TUI header 工作区标签后追加 `:<当前分支>`

Status: implemented

## Problem

TUI 顶部 header 左侧目前只显示 `PONY  ·  <工作区标签>`（如 `PONY  ·  ~/pony-agent`），用户
无法在界面内确认当前工作区处于哪个 git 分支。多分支并行开发（本仓常态：多会话 / 多 worktree）
下，误在错误分支上操作的成本高，且需要切出 TUI 跑 `git branch` 才能确认。

需求原文：「为 tui 的顶部工作区路径后增加“:<当前分支>”的显示」。目标输出形如
`PONY  ·  ~/pony-agent:main`。约束：分支探测不得 spawn git 子进程、不得新增 crate 依赖；
非 git 目录时 header 输出必须与改动前逐字节一致（不追加 `:`）。

## Decision

1. **新增纯函数探测模块** `crates/pony-tui/src/tui/git_branch.rs`：
   - `detect_git_branch(workspace: &Path) -> Option<String>`：从 `workspace` 向上逐级查找 `.git`；
     `.git` 为目录读 `<gitdir>/HEAD`；`.git` 为文件（worktree / submodule）解析 `gitdir:` 行，
     相对路径按 `.git` 文件所在目录解析后读该 gitdir 的 `HEAD`。首个 `.git` 命中即定局。
   - `HEAD` 为 `ref: refs/heads/<name>` ⇒ 返回 `<name>`（保留 `/`，trim 空白；名称含空白或
     控制字符时 fail-closed 返回 `None`）；detached HEAD（40/64 位十六进制）⇒ 返回前 7 位短 hash；
     其余/不可读/无仓库 ⇒ `None`。
   - 全程 `std::fs::read_to_string` 纯文件读，零子进程、零新依赖。
   - 常量 `GIT_BRANCH_REFRESH_MS = 2_000` 声明周期刷新的上限（AC3 ≤2000ms）。
   - 同文件以 `impl crate::tui::TuiState` 承载状态 helper：`refresh_git_branch(&mut self) -> bool`
     （重读并在值变化时返回 `true`）与 `git_branch_tick(&mut self, last: &mut Instant) -> bool`
     （未到周期返回 `false`，到点更新计时器并返回变化结果），让事件循环只留一行调用。
2. **状态缓存**：`TuiState`（`crates/pony-tui/src/tui/state.rs`）新增
   `pub git_branch: Option<String>`（`Default` 为 `None`，单行字段注释）；刷新方法放在
   `git_branch.rs` 的 `impl TuiState` 上，避免 `state.rs` 越过 3000 行规模门。
3. **刷新点**：
   - 启动入口 `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs` 的 `run_tui` 与
     `run_tui_demo_ask` 都调用同一 helper `init_header_context(&mut TuiState)`
     （初始化 `home_dir` + 读一次当前分支，避免撑大两个入口函数）；
   - `crates/pony-tui/src/tui/runtime_bridge/session_ops.rs::hydrate_state_from_session`
     在恢复会话改写 `state.workspace` 后立即重读；
   - 事件循环 `crates/pony-tui/src/tui/event_loop/mod.rs` 在 `git_branch_tick` 到点
     （`GIT_BRANCH_REFRESH_MS`；空闲 `poll_ms` 为 120ms，实际检查粒度远小于 2s）时重读，
     值变化时 `mark_immediate()` 触发重绘，未变化不置 dirty。
4. **渲染**：`crates/pony-tui/src/tui/render/mod.rs::ui` 在
   `workspace_header_label_with_home(&state.workspace, state.home_dir.as_deref())` 之后紧贴追加
   `:<branch>`（无分支不追加任何字节）；MINIMAL 后缀仍在分支之后。`left_w` 由含分支的
   `ws_name` 派生，因此宽/中/窄三档布局与右槽对齐自动包含分支宽度。
   `workspace_header_label_with_home` 的函数签名与口径保持不变（splash 调用零回归）。
5. **测试**：`crates/pony-tui/src/tui/tests/git_branch_header_tests.rs`（15 例）覆盖普通仓库、
   含 `/` 分支、trim、40/64 位 detached、`.git` 文件相对/绝对 gitdir、仓库子目录、非 git 目录、
   坏 HEAD（含多行/空白/控制字符）/坏指针、状态刷新与分支切换、刷新周期常数、header 渲染
   （含分支/无分支黄金行一致/三档宽度与右槽对齐/MINIMAL 后缀在分支之后）。

## Alternatives considered

- **`git rev-parse --abbrev-ref HEAD` / `git symbolic-ref` 子进程**：需要 `fork+exec` 与 PATH 查找，
  在 Windows 上行为/编码口径不同，还会受 git 配置、别名、钩子与「机器上没装 git」影响；且每次
  刷新都是一次进程创建开销。纯文件读零进程、零依赖、跨平台一致，故落选子进程方案。
- **引入 `git2`（libgit2）解析仓库**：能力完备但对一个「读 HEAD」的需求是重依赖（C 库编译成本、
  供应链接入、体积），且违反「不新增 crate 依赖」约束 → 落选。
- **每帧渲染时读取 `HEAD`**：header 每帧都画（流式期 160ms 一帧），无谓文件 IO；且把 IO 塞进
  渲染纯路径会让 `ui()` 的测试需写盘夹具。采用 `TuiState` 缓存 + 周期刷新 → 落选每帧读取。
- **事件驱动文件监听（notify/inotify/watcher）**：跨平台 watcher 依赖与平台分支复杂度高，分支
  切换本身是低频操作；2s 轮询已满足「切分支无需重启即可见」→ 落选。
- **把分支拼进 `workspace_header_label_with_home`（改签名）**：会破坏 splash 与既有调用契约
  （AC1 明确要求函数签名和口径不变）→ 落选；改为在 header 渲染处追加，探测与展示解耦。
- **只显示 detached 短 hash 之外的标记或隐藏 detached**：用户要求展示「当前分支」，detached 时
  短 hash 是 git 惯例且信息量最高（40/64 位全串太长会挤占右槽）→ 落选。
- **非 git 目录显示 `:<none>` 之类的占位**：AC2 要求此时输出与改动前逐字节一致 → 落选。

## Consequences

- 正：header 一眼可见当前分支，worktree / submodule / 仓库子目录均生效；切分支 ≤2s 自动更新。
- 正：不新增依赖、不 spawn 进程；非 git 目录输出零变化（旧行为完全兼容）。
- 负：`.git` 处于极端损坏状态（如首个 `.git` 命中但 HEAD 不可读，而更上层另有仓库）时不回退
  继续向上搜索，会显示无分支——按「`HEAD` 不可读 ⇒ `None`」口径属于预期 fail-closed。
- 测试与治理：单测 `cargo test -p pony-tui --lib git_branch_header_tests`；ADR 校验
  `npm run adr:check`；账本留痕见 `backlog/log/` 下本任务批次。

# Agent Note: 桌面端接入后台子智能体结算回传

Status: implemented

## Problem

后台子智能体跑完后，核心会记一条结算通知（`record_subagent_settlement`）写入父会话名下的
队列，并同步投进 `lead` 收件箱。TUI 端有完整消费链：事件循环每帧调
`consume_subagent_settlements`（`crates/pony-tui/src/tui/event_loop/mod.rs`）→
`drain_subagent_settlements_for_session` 取走并清空 → `format_subagent_settlement_message`
→ `enqueue_subagent_settlement_notice` 入用户消息队列。

桌面端（`src-tauri/`）**完全没有接入**：`src-tauri/src/commands/team.rs` 里有
`team_get_roster` / `team_get_subagent_runs` / `team_get_tasks` / `team_claim_task` /
`team_complete_task` 五个命令，没有任何一个读结算队列。后果是桌面端的后台子智能体结束后，
父会话只能靠轮询 `team_get_subagent_runs` 的状态位自行推断「跑完了没」，既不主动，
也拿不到结果摘要与停止原因——结算通知在桌面端被无限期堆积（核心侧
`MAX_SUBAGENT_SETTLEMENTS_PER_SESSION` 满后丢最旧的）。

核心能力已齐备且按会话隔离（`drain_subagent_settlements_for_session` 只取本父会话名下的
通知），缺口纯在桌面端未接线。

## Decision

在 `src-tauri/src/commands/team.rs` 新增 Tauri 命令 `team_drain_settlements(session_id)`，
并在 `src-tauri/src/lib.rs` 的 `invoke_handler` 注册。

语义与 TUI 的 `consume_subagent_settlements` 逐字对齐：

- **拉取即消费**：一次调用取走本会话名下全部未消费通知并清空；重复调用不会重复投递同一条
  （与核心 `drain_*` 的 `map.remove(parent)` 同源）。
- **Fail-closed**：`session_id` 缺失或空白 ⇒ 返回空的统一结构体
  `{"notices":[],"message":""}`，绝不跨会话取走他人通知——与同文件 `team_get_roster` /
  `team_get_tasks` 的空会话隔离口径一致。
- **单一稳定返回形态**：统一返回 `{"notices": [...], "message": "..."}`
  （`notices` 供前端按条处理，`message` 为 `format_subagent_settlement_message` 拼装的整段文本），
  无待处理通知时返回 `{"notices":[],"message":""}`（空列表 + 空串），避免「空数组 vs 结构体」双形态分叉导致前端读取 `.notices` / `.message` 时出现不可靠分支。
- 不新增事件推送：本命令是拉取入口，桌面端按既有轮询节奏调用即可，不引入新的推送通道。

## Alternatives considered

- **桌面端新增 Tauri 事件推送（子智能体结算时 emit 事件）**。落选：引入一条新的跨进程通知
  通道，需要前端订阅、丢失重放与生命周期管理；而结算队列本身已是「拉取即消费」的成熟形态，
  拉取入口即可闭环。事件推送留作后续优化，不在本波次。
- **让桌面端复用 TUI 的 `enqueue_subagent_settlement_notice`（入用户消息队列）**。落选：那是
  TUI 状态机内部结构（`TuiState.queued_user_messages`），桌面端没有对应队列；硬接会把桌面端
  绑到 TUI 的内部表示上。返回结构化 `notices` + `message`，由桌面端自行决定呈现位置。
- **不接线，仅在桌面端 UI 上轮询 `team_get_subagent_runs` 的状态位**。落选：状态位只能说明
  「结束了」，拿不到停止原因与输出摘要；且未消费的结算通知会一直堆积到被核心丢弃。

## Consequences

- **正向**：桌面端后台子智能体结束后，父会话能主动取到带停止原因与输出摘要的结算通知，
  与 TUI 行为一致；结算队列不再在桌面端无限堆积。
- **兼容**：纯新增命令，不改任何既有命令的签名与返回；命令面一致性测试
  （`src-tauri/tests/tauri_command_surface.rs` 的「声明即注册」双向校验）自动覆盖新命令。
- **验证**：`cargo-lane check -p pony-agent --all-targets` exit 0；
  `cargo-lane test -p pony-agent --test tauri_command_surface` 3 passed / 0 failed。
- **已知遗留**：桌面端仍需前端按节奏调用本命令（无自动推送）；任务级 `write_scopes` 仍只是
  元数据；`MAX_TEAM_MEMBERS=16` 无移除 API。

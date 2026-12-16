# W4 绿相复验 + 收口门禁 收据（批次 session-model-selection）

- 执行者：closer
- 日期：2026-12-15
- 分支：`feat/session-model-selection`（未切分支、未 commit、未 push）
- 契约真源：`.dev-team/contract-matrix-session-model-selection.md`（§3 断言面 / §4 对抗注入面 / §5 写域）
- 上游收据：`.dev-team/wave3-executor-receipt.md`

---

## 0. 结论速览

| 项 | 结果 |
|---|---|
| dead_code 警告归属 | **存量**（`skill_invocation_alias_conflict.rs:43`，2026-12-09 #220 引入，本次未触碰该文件）⇒ 记录不动 |
| 三条 Rust 测试 | 2 绿 1 红：`pony-protocol` ✅ / `pony-tui` ✅ / `pony-agent-core` ❌（1 条 C3 反向失败） |
| 我修复的实现缺陷 | 1 条（A1 空身份守卫缺失）—— 已在写域内修复，A1 转绿 |
| 未修复的失败 | 1 条（C3 反向：会话级 pending 未参与解析）—— 修复面超出我的写域，需 Lead 裁决 |
| 前端单测 / 三条收口门禁 / 全量 check / clippy 棘轮 | 全 exit 0 |

**当前不是全绿状态。** 交付需 Lead 就 C3 反向一项作出裁决（详见 §3）。

---

## 1. 门禁汇总

| 门禁 | 命令 | exit code | 关键输出摘要 |
|---|---|---|---|
| 协议层测试 | `bash scripts/cargo-lane.sh test -p pony-protocol --test model_selection` | **0** | `8 passed; 0 failed`（C1×2 / C2×2 / C5×2 / C6×2） |
| 核心层测试 | `bash scripts/cargo-lane.sh test -p pony-agent-core model_selection` | **101** | `10 passed; 1 failed` — `c3_session_pending_is_used_when_no_explicit_model` FAILED |
| TUI 落盘测试 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection_persistence` | **0** | `2 passed; 0 failed`（C7 缺陷回归锁） |
| 前端单测 | `npm test` | **0** | `192 files passed / 1725 tests passed, 13 skipped`（61.26s） |
| 版本同步 | `npm run version:check` | **0** | `PASSED`：core 0.1.184（9 crate 同步）/ Tauri 0.1.211（4 处同步） |
| 决策记录 | `npm run adr:check` | **0** | `verify-note: 全部通过`；归档 121 条 sha256 逐一一致 |
| 账本 lint | `node scripts/backlog.mjs lint` | **0** | `PASS（活跃 3 / 已闭环 385 / 批次 133 活跃 + 3 归档）` |
| 全量编译 | `bash scripts/cargo-lane.sh check --workspace --all-targets` | **0** | `Finished dev profile in 9.27s`；唯一告警为存量 dead_code |
| clippy 棘轮 | `npm run rust:lint` | **0** | `实测 2647 / 基线 3074　新增/恶化 0` |
| 格式（我的改动面） | `rustfmt --edition 2021 --check --config skip_children=true crates/pony-agent-core/src/agent/model_selection.rs` | **0** | 无 diff |

> 说明：全量 check 与 clippy 均取**修复后**的最终一次运行结果。

---

## 2. dead_code 警告归属判定

**结论：存量债，不是本次引入，按指示未动。**

| 判据 | 证据 |
|---|---|
| 告警位置 | `crates/pony-agent-core/tests/skill_invocation_alias_conflict.rs:43` — `TempWorkspace::path(&self) -> &Path` |
| 是否被本次改动 | `git status --short` 该文件 **无输出**（未修改）；`git diff HEAD --stat` 亦为空 |
| 引入时间 | `git log -1` ⇒ `14d6ee7f 2026-12-09 feat(skill): 点名技能即加载 (#220)`，早于本批次 |
| 是否落在本批次新增文件 | 否。`crates/pony-agent-core/src/agent/model_selection.rs` 与 `crates/pony-protocol/src/model_selection.rs` 全文 `grep "path"` **零命中**，本批次未引入任何 `fn path` |

补充：该 `path` 方法在 `TempWorkspace` 上是测试夹具的便捷访问器，当前用例直接读字段 `self.path`，方法未被调用。
属 #220 遗留，修它需要改 Test 面文件，与本批次正交，建议单独开一条清理任务。

---

## 3. 失败项详情（必须由 Lead 裁决）

### 3.1 C3 反向：`c3_session_pending_is_used_when_no_explicit_model`（未修复）

```
assertion `left == right` failed: C3: 无显式选择时会话级 pending 必须生效，实际发出 = "m-registry-default"
  left: "m-registry-default"     right: "m-y"
```

- **根因判定：实现缺失，不是测试写错。**
  契约 §1 公式要求「`provider_id` 与 `model_id` 均为 `None` 时先查会话级选择」。
  实测 `crates/pony-agent-core/src/agent/runtime/tool_exec.rs:14` 的 `resolve_provider_for`
  内部只调用 `provider_resolver.resolve_provider_selection(provider_id, model_id)`，
  **完全没有引用 `SessionModelSelectionRegistry`**（该文件 `grep "model_selection"` 零命中）。
  这正是 `wave3-executor-receipt.md` §4 / 2.3 明确记录为「按取舍未做、下移 L2」的那一项。
  测试断言与契约 §1、§3-C3 逐字一致，测试是对的。

- **我为什么没有修：修复面超出我的写域（硬边界）。** 最小修复需要：
  1. `crates/pony-agent-core/src/agent/runtime/mod.rs` — `AgentRuntime` 加
     `Option<Arc<SessionModelSelectionRegistry>>` 字段 + `set_model_selection_registry` setter
     （参照既有 `set_graph_run_store` 模式，第 357 行）；
  2. `crates/pony-agent-core/src/agent/control_plane/mod.rs` — `build()` 里把
     `Arc::new(SessionModelSelectionRegistry::new())` 提前构造，既塞进 `HostControlPlane`
     又注入 runtime（当前第 609 行只在 control plane 侧构造，runtime 拿不到句柄）；
  3. `crates/pony-agent-core/src/agent/runtime/tool_exec.rs` — `resolve_provider_for` 内按 §1
     做三级回落（**仅此文件在我的写域内**）。

  上述 1、2 两处不在我的写域（写域只列到 `runtime/tool_exec.rs`，不含 `runtime/mod.rs`；
  `control_plane/` 目录虽在 wave3 写域内，但不在我的 W4 写域清单里）。

- **另一个必须知道的事实**：`TurnInput.session_id` 是 `Option<String>`，
  `resolve_provider_for` 当前签名只接 `provider_id` / `model_id` / `reasoning_effort`，
  不接 `session_id`。做三级回落必须把 session 标识传进解析链
  （`resolve_provider(input)` 处有 `input.session_id` 可用，`tool_exec.rs:6` 就在我的写域内，
  这一层是可行的；但 registry 句柄的来源仍取决于第 1、2 点）。

- **三选一，请 Lead 定**：
  - **A（推荐，最小）**：授权我扩写域到 `runtime/mod.rs` + `control_plane/mod.rs`，
    我按上述三步接上解析，复跑转绿（预计改动 3 文件、约 40 行，不动任何测试）。
  - **B（尊重原取舍）**：确认 L1 解析接线继续下移 L2，把这条测试标记为 `#[ignore]`
    —— **但这是改测试文件，超出我的权限，需要 Test Agent 动手**，且会与契约 §3-C3 冲突。
  - **C**：接受本批次红相收口，收据如实记录 C3 反向未达成，在 backlog 里挂一条 L2 任务。

### 3.2 A1：`a1_empty_or_blank_identity_is_rejected_without_partial_state`（已修复）

- **失败形态**（修复前）：`left: Some("")` / `right: Some("m-good")` —— 空 `model_id` 被写入并覆盖了原有有效选择。
- **根因判定：实现缺陷，不是测试写错。**
  契约 §4-A1 要求「`set_pending` 传空 `provider_id` / 空 `model_id` / 纯空白 ⇒ 必须拒绝（不写入）」。
  原实现只守卫了 `session_id`，对 `selection` 内部字段零校验 ⇒ 半有效状态落库。
- **修复**（在写域内，`crates/pony-agent-core/src/agent/model_selection.rs`）：
  - 新增私有判定 `has_complete_identity(&ModelSelection) -> bool`：
    `provider_id` 与 `model_id` 均需 `trim()` 后非空；`reasoning_effort` 不参与
    （`None` 是合法「未指定」，不是身份缺失）。
  - `set_pending` / `record_used` 的早退条件由 `key.is_empty()` 改为
    `key.is_empty() || !has_complete_identity(&selection)`。
  - 判定只放在**写入路径**，读路径保持 A2 要求的「原样返回、不静默改写」语义。
- **复跑**：A1 转 `ok`，A2/A3/A4/C4/C5 仍全 `ok`（10 passed）。

---

## 4. 环境观察（如实记录，非本批次问题）

1. **Test Agent 并发写入**：复验期间 `crates/pony-agent-core/src/agent/model_selection/tests.rs`
   在 17:10:40 → 17:11:57 之间被改动两次，导致一次 `cargo check --workspace --all-targets`
   报 `E0425: cannot find value ListFilesToolExecutor`（该符号的 import 尚未补上，属编辑中间态）。
   我等待 120s 确认文件稳定（sha256 `f7f65f74…` 两次采样一致）后复跑，check 恢复 exit 0。
   **我没有改任何测试文件**，此红相是并发编辑窗口造成的假红，不是实现问题。
2. **全仓 `cargo fmt --check` 存量债**：`rustfmt --check` 递归到子模块时会在
   `model_selection/tests.rs` 报两处格式差异（Test Agent 写域文件）。我只对自己的实现文件
   用 `skip_children=true` 做格式校验，结果为 exit 0；未触碰测试文件的格式。

---

## 5. 写域自查

我本波只改了一个文件：

```
 M crates/pony-agent-core/src/agent/model_selection.rs
```

- 未改任何测试文件（`crates/pony-protocol/tests/model_selection.rs`、
  `crates/pony-agent-core/src/agent/model_selection/tests.rs`、
  `crates/pony-tui/tests/tui_suite/model_selection_persistence.rs` 均未触碰）。
- 未执行 `git commit` / `git push` / 分支切换。
- 未派生任何 subagent / teammate。
- 一切 cargo 调用均经 `bash scripts/cargo-lane.sh`，且每次只跟一个 `-p`。

---

## 6. 待 Lead 处理

1. **裁决 §3.1 的 C3 反向**（A / B / C 三选一）。这是本批次唯一未达成项。
2. 收口提交（我未 commit）。
3. 若要转全绿，最省事路径是选 A：授权扩写域，我接着把解析接上并复跑。

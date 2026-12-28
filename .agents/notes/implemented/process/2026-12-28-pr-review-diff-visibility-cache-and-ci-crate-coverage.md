# Agent Note: 修复 PR 无头审核盲审、审核二进制缓存失效与新增核心包 CI 覆盖缺口

Status: implemented

## Problem

对 2026-12-26 至 2026-12-28 的 `PR Review & Redline Gate`（PR #367/#369/#371）与 `CI` 运行日志复盘后，确认存在四处导致自动审核失效或门禁漏测的根因：

1. **模型变量漂移**：仓库变量 `PONY_REVIEW_MODEL` 被覆写为 `workbuddy/deepseek-v4.1-flash`，覆盖了 `.github/workflows/pr-review.yml` 的默认模型 `deepseek-free`。
2. **无头只读审核“盲审”（P0）**：
   - `GitDiff`（`builtin:git_diff_remote`）在 `crates/pony-protocol/src/tool_contract/schema.rs` 对模型暴露的参数名为 `targetRef`（camelCase），而 `crates/pony-tools/src/git_search.rs` 的 `GitDiffRemoteArgs` 字段为 `target_ref` 且未加 serde alias；模型传入 `targetRef` 时被静默忽略，退化成对干净 `trusted-base` 工作树执行 `git diff HEAD`，恒返回空 diff；同时非零 git 退出码也被静默吞掉。
   - `headless_readonly` 与 `readonly_auditor` 配方挂载的 `GitReadExtensionsModule`（`GitLog`/`GitShow`/`GitStatus`/`GitRevParse`/`GitMergeBase`）仅将 handler 注册进了 `governed_executor`，未同步登记进 `AgentRuntime` 的 `CapabilityRegistry`，导致每次调用在路由阶段直接报错「未找到与工具对应的 capability registry 条目」。两处叠加使审核模型完全无法读取 PR diff（PR #367/#371 因证据缺失 fail-closed 误阻断，PR #369 则在未见 diff 的情况下误判 `PASS`）。
3. **审核二进制缓存 100% 失效（P1）**：`.github/workflows/pr-review.yml` 的 `pony-review` job 显式声明了 `permissions` 却缺少 `actions: write`，导致 `actions/cache@v4` 每次写缓存被拒绝（`cache write denied: token has no writable scopes`）；同 job 的 `actions-rust-lang/setup-rust-toolchain@v1` 未设 `cache: false`，在无 `Cargo.toml` 的工作区根目录触发 `Swatinem/rust-cache` 报错；且缓存 key 漏列 `crates/pony-workflow/**` 与 `crates/pony-http/**`。
4. **新增核心包漏跑 PR CI 单测（P0）**：工作区新增的 `crates/pony-workflow` 与 `crates/pony-http` 未收录进 `scripts/ci-scope.mjs` 的 `CORE_CRATE_PREFIXES` 与 `.github/workflows/ci.yml` 的 Linux/Windows nextest `-p` 清单，导致改它们时既漏跑自身单测，又因落入兜底分支误触发前端全量构建。

相关既有决策：
- [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)
- [2026-11-20-ci-scope-split.md](2026-11-20-ci-scope-split.md)
- [2026-12-15-auto-merge-and-pony-agent-review.md](2026-12-15-auto-merge-and-pony-agent-review.md)

## Decision

1. **切换审核模型至 `deepseek-free`**：将仓库变量 `PONY_REVIEW_MODEL` 更新为 `deepseek-free`，与 `.github/workflows/pr-review.yml` 保持一致。
2. **修复 `git_diff_remote` 参数对齐与错误语义（`crates/pony-tools/src/git_search.rs`）**：
   - 为 `GitDiffRemoteArgs::target_ref` 增加 `#[serde(alias = "targetRef")]`，保持 `schema.rs` 47 项内建冻结描述符哈希不变的同时正确接收模型传参。
   - 复用 `git_read_extensions::validate_git_ref` 做反注入校验，并显式传入 `--no-pager --no-ext-diff --no-textconv` 与净化 git 环境变量。
   - 校验 git 退出状态：非 git 目录（`not a git repository`）保持 `pa108` 约定的优雅空返回（`has_remote: false`）；真实 git 仓库内无效 ref 或命令失败直接返回 `Err`，消除静默空 diff。
3. **打通 `RecipeExtension` 到 `CapabilityRegistry` 的注册链路（`crates/pony-tools/src/capability_bridge.rs`、`crates/pony-agent-core/src/agent/runtime/builder.rs`）**：
   - 为 `CapabilityRegistry` 增加 `dynamic_tool_aliases` 与 `register_assembled_extensions(&mut self, assembled: &AssembledCapabilities)`，将动态扩展描述符（`ToolDescriptorSource::Dynamic`）按原 `handler_provenance.source_id`（不冒充 `builtin-tools`）登记为可用 capability，并将 `model_name`/`primitive_name`/`descriptor_id`/`aliases` 映射至对应 `capability_id`。
   - 在 `AgentRuntimeBuilder::build()` 统一调用 `register_assembled_extensions`，一次覆盖 `headless_readonly` 主审与 `readonly_auditor` 只读子智能体。
   - 在 `crates/pony-tools/src/git_search.rs` 与 `crates/pony-agent-core/src/agent/runtime/tests/wave3_capability_snapshot.rs` 新增端到端回归测试，模拟 `trusted-base` 环境验证 `GitDiff(targetRef)` 与全部 5 个只读 Git 扩展工具均可真实产出 PR 差异。
4. **修复 `pr-review.yml` 缓存与 `ci.yml`/`ci-scope.mjs` 新增包覆盖**：
   - `.github/workflows/pr-review.yml`：`pony-review` 增加 `actions: write` 权限、`setup-rust-toolchain@v1` 增加 `cache: false` 与 `rustflags: ""`，并在缓存 `hashFiles` 补入 `trusted-base/crates/pony-workflow/**` 与 `trusted-base/crates/pony-http/**`。
   - `scripts/ci-scope.mjs` 与 `scripts/ci-scope.spec.sh`：`CORE_CRATE_PREFIXES` 补入 `crates/pony-workflow/` 与 `crates/pony-http/` 并补齐正负样本断言（N6–N9）。
   - `.github/workflows/ci.yml`：`verify-linux`（nextest + `--doc`）与 `verify-win`（`--lib`）均补入 `-p pony-workflow -p pony-http`。

## Alternatives considered

1. **修改 `schema.rs` 将 `targetRef` 改为 `target_ref`**。否决：`builtin:git_diff_remote` 属于 47 项冻结内建工具面，改 schema 会破坏 `tool_surface_singularity` 哈希契约且影响既有提示词与模型习惯；在 `GitDiffRemoteArgs` 加 `#[serde(alias = "targetRef")]` 可同时兼容 camelCase 与 snake_case 且零契约破坏。
2. **在 `pr-review.mjs` 中直接把全量 `git diff` 拼进提示词绕过工具调用**。否决：大型 PR（如含 `Cargo.lock` 的 40+ 文件改动）会撑爆上下文窗口，且仍会让 `GitDiff` 与 `GitReadExtensions` 在所有无头只读场景持续损坏；修复运行时工具链才能从根源支持按需检视与子智能体并行审查。
3. **在 `tool_exec.rs` 为动态扩展绕过 `CapabilityRegistry` 直调 `tool_executor`**。否决：会制造双执行路径，破坏可观测性与 `CapabilityInvocationRecord` 来源归因；将 `RecipeExtension` 按真实 `source_id` 正式注册进 `CapabilityRegistry` 保持单一路由且不冒充 `builtin-tools`。
4. **本次同时把 `Pony Agent Review` 加入 `main` Ruleset 必需检查或改为与 CI 并行**。否决：用户选择先保持 CI 后串行触发且不动远端 Ruleset，先让审核本身恢复真实读 diff、切到 `deepseek-free` 并打通缓存与单测覆盖，后续可按需独立演进。

## Consequences

- 正面：无头只读审核可真实读取 `base...head` 差异、提交日志与目标版本文件内容，消除“盲审”导致的误阻断与误放行；`pony-review` 缓存可正常写入复用，冷编译时间下降且消除根目录 `rust-cache` 报错噪音；`pony-workflow` 与 `pony-http` 纳入 PR CI 必测且不再误触发前端全量构建。
- 代价：本 PR 命中 `.github/redline-paths.txt`（`.github/workflows/**`、`scripts/ci-scope*`），按既有红线策略审核通过后仍需人工确认合并。
- 机械门禁覆盖：`bash .agents/skills/write-adr/verify-note.sh`、`bash scripts/ci-scope.spec.sh`、`npm run ci:win-guard:check`、`npm run actions:policy`、`npm run rust:lint`、`cargo test` 端到端回归测试。

# Agent Note: ponycli 对齐 TUI 注册表优先选路并接入 `--provider`（B1795839268766）

Status: implemented

## Problem

`crates/pony-cli/src/main.rs` 中的 `DynamicProviderResolver::resolve_provider_selection` 此前丢弃了
`provider_id` 与 `model_id` 入参，恒定返回 `gateway_fallback_selection`（硬编码 `ponyllm` 网关），
且 `run_single_turn` 硬编码 `provider_id: Some("ponyllm")`。导致同机同配置（`providers.json`）下
`ponycli` 与 TUI 行为不一致，用户无法通过注册表配置或 `--provider` 选择自定义 provider。

## Decision

1. **CLI 参数面（`crates/pony-cli/src/lib.rs`）**：
   - 新增 `--provider <id>` 参数，拒绝空值或纯空白值（fail-closed）；
   - 记录 `model_explicit` / `gateway_explicit` / `api_key_explicit` 显式覆盖标记；
   - `--provider` 与 `--gateway`/`--api-key` 互斥，同时传入时在解析阶段报错退出（`ExitCode::Usage` = 2），禁止静默丢弃任一参数。
2. **启动前 fail-closed 校验与横幅对齐（`crates/pony-cli/src/main.rs`）**：
   - `validate_explicit_provider()` 在启动回合前校验显式 `--provider <id>` 是否存在于 `ProviderRegistryStore`，未命中时打印可用 provider 列表并以 `ExitCode::Usage`（2）退出；
   - 启动横幅展示实际解析后的 `Provider` / `Model` / `Endpoint`，不再固定打印 `args.model` / `args.gateway_url`。
3. **选路优先级契约（`DynamicProviderResolver::resolve_provider_selection`）**：
   - 优先级：**显式 `--provider <id>`（命中注册表） > 显式 `--gateway` / `--api-key`（走网关兜底） > 注册表 `selected_provider_id`（与 TUI 对齐） > 网关兜底（`gateway_fallback_selection`）**；
   - 在注册表分支下，若调用方显式指定了 `-m <model>` 且该模型未登记在 `providers.json` 中，保留显式 `resolved.model` 而不静默回落注册表默认模型。

## Alternatives considered

- **方案 A：继续保持 CLI 恒走网关，仅在 `--provider` 存在时查注册表**。落选：同机配置了 `providers.json` 的用户在无参数运行 `ponycli` 时仍与 TUI 行为分裂，且无法复用已配好的 provider 与密钥；而通过 `gateway_explicit`/`api_key_explicit` 保护显式 CLI 网关覆盖，即可兼顾向后兼容无头脚本。
- **方案 B：允许 `--provider` 与 `--gateway`/`--api-key` 共存并互相覆盖**。落选：容易引发协议/密钥来源歧义（例如注册表是 Anthropic 协议而 `--gateway` 指向 OpenAI 兼容网关），互斥报错更清晰且符合 fail-closed 原则。
- **方案 C：未知 `--provider` 静默回落默认网关**。落选：拼写错误会导致请求被静默发往硬编码默认网关，违背用户意图且排障困难；启动前 fail-closed 并列出可用 id 可立即暴露错误。

## Consequences

- `ponycli`（单轮与 REPL）与 TUI 统一为「注册表优先」，显式 `-g`/`--gateway` 或 `--api-key` 仍可强制走网关（环境变量 `PONYLLM_GATEWAY_URL` 在本机已选定注册表 provider 时让位于注册表，`--help` 已明示）。
- `crates/pony-cli/src/lib.rs` 与 `main.rs` 新增 10 条单元测试覆盖 `--provider` 解析、互斥冲突、未知 provider fail-closed、显式 `--gateway`/`--api-key` 覆盖及显式 `-m` 保留，且 `cli_suite` 12 条集成测试全绿。

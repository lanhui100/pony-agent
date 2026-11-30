# pony-provider（L2 模型提供方层）

与外部大模型服务通信的**唯一出口**：请求构造、流式解析、重试、压缩、模型窗口与密钥存取。
前端与 `src-tauri` 一律不直接发模型请求（根 `AGENTS.md` 不变量 1）。

## 配置与语义（Configuration & Semantics）

- `provider`：各厂商适配（OpenAI 兼容 / Anthropic / Gemini 等）与统一 `ToolCall` / `ToolResult` 流式映射，
  工具定义复用 `pony_protocol::tool_contract`，裁剪策略复用 `pony_protocol::tool_pruner`。
- `config`：provider 注册表归一化（`ResolvedProviderSelection`、`UpstreamPolicy`）。
- `retry`：`ProviderRetryPolicy` / `BackoffConfig` / `is_rate_limit_error`，限流退避的判据单点在此。
- `secret_store`：`SecretStore` trait + 系统钥匙串实现（service 名 `pony-agent`）；测试态走内存实现。
- `model_window` / `compression`：上下文窗口探测与请求体压缩。

## 限制与边界（Limitations）

- 不允许 `rusqlite` / `tauri`（L2 分层门）：持久化归 `pony-storage`，GUI 宿主归 `src-tauri`。
- 重试只覆盖可安全重放的请求；流式响应中断后的语义由上层 turn 生命周期决定，本 crate 不接管。
- 密钥**永不**落日志、永不回显；新增日志点前先确认不打印 header 与 body 凭证。

## 验证

- `npm run rust:lint:provider`（基线 `scripts/clippy-baseline-provider.json`）
- `npm run layering:check`（L2 依赖白名单）

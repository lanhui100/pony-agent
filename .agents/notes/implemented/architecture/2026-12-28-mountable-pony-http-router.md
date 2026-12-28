# Agent Note: 可挂载式 Axum HTTP 路由器 pony-http 架构（库模式、Principal 注入与租户强隔离）

Status: implemented

- **关联提交**：`e510ba9e`（PR `#367`）
- **相关记录**：
  - `.agents/notes/implemented/architecture/2026-12-28-minimal-pony-workflow-engine.md`（底层 `pony-workflow` 引擎契约）
  - `.agents/notes/implemented/architecture/2026-11-29-crate-layering-enforcement-and-host-io-convergence.md`（工作区 L0–L5 分层契约）

## Problem

在引入 `pony-http` 之前，HTTP 服务能力内嵌在 `crates/pony-cli/src/http_server.rs` 的独立监听进程中，难以满足业务宿主应用的嵌入式集成需求：

1. **无法作为库挂载进既有业务服务**：宿主已有自己的 Axum 服务、端口监听、TLS 终止、网关路由与认证体系（JWT / OAuth / Session），独立二进制监听模式会迫使运维额外托管进程与反代转发，增加部署与鉴权割裂。
2. **缺少统一、与具体鉴权实现解耦的多租户主体契约**：不同业务方的认证协议各异，若 HTTP 层硬编码某一种鉴权方式，复用性会严重受限；而若缺乏强制主体校验与租户归属校验，多租户共享同一工作流存储时存在跨租户读取/恢复运行实例及并发创建 `run_id` 的 TOCTOU 越权风险。
3. **缺少面向 `pony-workflow` 与 `Turn` 的标准化错误码与路由面**：需要一套与 `pony-cli` 既有 `http_server.rs` 兼容路径隔离、可直接复用的 REST 路由与确定性错误映射契约。

## Decision

新增 L5 层纯库 crate `crates/pony-http`（已在 `Cargo.toml`、`scripts/check-crate-layering.mjs` 与 `scripts/check-version-sync.mjs` 登记，禁止依赖 `rusqlite` 与 `tauri`），并在 `crates/pony-cli` 提供薄适配层 `crates/pony-cli/src/pony_http_adapter.rs`：

1. **严格库模式（零端口绑定）与可挂载路由面**：
   - `pony_http::router(state: PonyHttpState) -> axum::Router`（`crates/pony-http/src/lib.rs`）只构造并返回 `axum::Router`，绝不绑定 TCP 端口或启动独立服务器；业务宿主通过 `.nest("/agent", pony_http::router(state))` 或 `.merge(...)` 挂载（验证样例见 `crates/pony-http/examples/live_acceptance_host.rs`）。
   - 暴露 5 个标准端点：
     - `GET /health`（无鉴权健康探针，返回 `service` 与 `version`）
     - `POST /v1/turns`（通过宿主注入的 `TurnHandler` 执行单轮 Turn，请求体 `StartTurnRequest` 向后兼容 `pony-cli` `StartTurnBody` 的 `camelCase` 字段）
     - `POST /v1/workflows/runs`（启动工作流运行）
     - `GET /v1/workflows/runs/{run_id}`（查询工作流运行快照）
     - `POST /v1/workflows/runs/{run_id}/resume`（携带 `resumeToken` 恢复挂起运行）
2. **鉴权解耦：`Principal` + `AuthenticatedPrincipal` 提取器**：
   - `pony-http` 不内置 JWT/OAuth/Session 校验逻辑，约定宿主前置认证中间件将 `Principal { tenant_id, subject, scopes, attributes }` 注入 `http::Request::extensions()`（`crates/pony-http/src/principal.rs`）。
   - 所有受保护端点强制使用 `AuthenticatedPrincipal` Axum 提取器：缺失 `Principal` 或 `tenant_id` / `subject` 为空字符串时一律 fail-closed 返回 `401 Unauthorized`。
   - 提供两个可选 Tower Layer 辅助件：`StaticPrincipalLayer`（本地开发/单租户/嵌入式 CLI）与 `PrincipalHeaderLayer`（从受信任上游网关头 `x-pony-tenant-id`、`x-pony-subject`、`x-pony-scopes` 提取注入）。
3. **工作流运行的多租户强隔离与原子预占（防 TOCTOU 与跨重启越权）**：
   - `POST /v1/workflows/runs`（`crates/pony-http/src/handlers/workflows.rs`）启动前先在 `PonyHttpState` 执行内存级原子预占 `try_reserve_run_owner(workflow_id, run_id, tenant_id)` 消除并发竞态，再查持久化存储（若存储报错或已存在则回滚预占，同租户返回 `409 Conflict`，跨租户返回 `403 Forbidden`），并在 `WorkflowState.metadata` 写入 `_pony_tenant_id` 与 `_pony_subject` 随快照持久化；若 `engine.start` 失败则立即 `release_run_owner` 防止幽灵缓存。
   - `GET /v1/workflows/runs/{run_id}` 与 `POST /v1/workflows/runs/{run_id}/resume` 通过 `verify_run_tenant_ownership` 先查内存缓存再查持久化快照中的 `_pony_tenant_id`：跨进程重启后即使内存缓存为空，仍以持久化快照元数据为真源；元数据缺失或租户不匹配一律 fail-closed 返回 `403 Forbidden`。
4. **统一错误信封与薄适配层**：
   - `HttpError`（`crates/pony-http/src/error.rs`）统一序列化为 `{"error": {"code": "...", "message": "..."}}`，并将 `WorkflowError` / `CheckpointStoreError` 确定性映射到 HTTP 状态码（`NotFound -> 404`、`RunNotSuspended/InvalidResumeToken/Locked/ResumeAlreadyConsumed -> 409`、`HookDenied/HookTerminated -> 403`、`MaxStepsExceeded/MaxDepthExceeded -> 422`、`InvalidRunId -> 400`、`Serialization/Io -> 500`）。
   - `crates/pony-cli/src/pony_http_adapter.rs` 提供 `ControlPlaneTurnHandler` 与 `build_http_state`，将 `HostControlPlane` 适配为 `pony_http::TurnHandler`，不破坏 `crates/pony-cli/src/http_server.rs` 既有兼容路径。

## Alternatives considered

- **直接改造 `crates/pony-cli/src/http_server.rs` 并将其作为独立服务部署**：落选。`pony-cli` 是 L5 可执行入口并承载了 CLI/Web 托管与大量宿主细节；直接复用无法让外部 Rust/Axum 业务服务以库依赖形式内嵌挂载，且容易与 `pony-web` 等独立入口的鉴权/静态资源逻辑互相牵制。
- **在 `pony-http` 内置 JWT / API Key 鉴权中间件**：落选。不同宿主系统的身份源、签名算法、吊销列表和租户声明格式差异巨大；将鉴权下沉为 `Request::extensions()` 中的 `Principal` 契约，可让宿主零改造复用既有认证链，同时通过 `AuthenticatedPrincipal` 保证默认 fail-closed。
- **仅靠内存 `run_owners` 映射表维护租户归属，不写入持久化快照元数据**：落选。服务重启或水平扩容后内存表清空，会造成旧 `run_id` 租户归属丢失，进而产生越权访问或误拒；将 `_pony_tenant_id` 持久化到 `WorkflowState.metadata` 并以内存预占解决创建期并发 TOCTOU，同时满足跨重启安全与并发安全。

## Consequences

- **正向收益**：宿主服务可在同一 Axum 进程内通过 `.nest(...)` 挂载 Agent Turn 与 Workflow REST API，复用现有 TLS、网关、监控与认证中间件；多租户隔离与错误码契约由 `crates/pony-http/tests/router_integration.rs` 及 `crates/pony-http/examples/live_acceptance_host.rs` 验证。
- **边界与约束**：`pony-http` 仅提供核心 JSON REST 路由，不内置限流、CORS、CSRF、静态 SPA 托管或 WebSocket（这类面向独立远端 Web/App 宿主的能力由 `crates/pony-cli` 的 `pony-web` 层承担，或由业务宿主自身的 Tower 中间件栈配置）。使用 `PrincipalHeaderLayer` 时，宿主必须确保仅在受信任反代/网关之后启用，防止客户端伪造 `x-pony-*` 请求头。
- **治理登记**：`crates/pony-http` 已纳入 `scripts/check-crate-layering.mjs`（L5，禁止直连 `rusqlite`/`tauri`）与 `scripts/check-version-sync.mjs`。

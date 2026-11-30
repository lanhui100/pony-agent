# pony-observability（L1 可观测性层）

Agent Trace 的**唯一上报契约面**：OpenTelemetry（`otel`）与 PonySentry（`ponysentry`）两条通路的装配与门禁。

## 配置与语义（Configuration & Semantics）

- `otel`：公开签名只使用中性类型（`AttrValue`、各类 `*SpanInput`、`OtelConfig`），OTel SDK 类型封装在私有实现里，
  因此单测可以无网络、无全局态地驱动契约。
- **隐私默认关闭**：全局上报开关默认关，关闭态由 `GatedSampler` 直接返回 `Drop`，保证零 span 分配、零网络出口。
  手动上传（`force_export_session_trace`）是逐次授权的旁路，RAII 守卫递增/递减，**不改变**开关末态。
- 导出通路：OTLP/HTTP-protobuf（reqwest 异步客户端）+ `BatchSpanProcessor` 后台线程。
- `ponysentry`：`PonySentryClient` + `sanitize` / `sanitize_json`（面包屑、异常、帧的脱敏后再出网）。

## 限制与边界（Limitations）

- 不允许 `rusqlite`（L1 分层门）：本层不碰本地库，持久化归 `pony-storage`。
- 不负责「要不要上报」的产品决策——开关值由上层（设置 / 环境变量）注入，本 crate 只保证关闭态的零成本。
- 脱敏是**尽力而为**的字符串处理，不是安全边界：新字段接入前必须补 sanitizer 用例。

## 验证

- `npm run rust:lint:observability`（基线 `scripts/clippy-baseline-observability.json`）
- `ponygo observe audit --level ob1`（可观测性治理维度；声明真源 `docs/observability.yaml`）

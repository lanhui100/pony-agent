# Agent Note: 引入 langfuse-trace 技能（按 trace_id 取真实链路）

Status: implemented

## Problem

排查 agent 行为时，最硬的证据是 Langfuse 里的 trace（思考树、工具调用、token 与耗时），但本仓只有
`scripts/observability/check-langfuse.sh`：它回答「语义轨是否可达、有没有新 trace」，不回答「这一轮
为什么失败、第几步开始跑偏」。后者目前只能手工拼 curl + 读 JSON，查询串与字段名每次重建，且没有
退出码契约——子智能体拿不到机器可判的结论。同时「克隆仓库到另一台机器」这个场景要求能力随仓库走，
只装全局技能会失效。

## Decision

把 `langfuse-trace` 技能装进本仓 `.agents/skills/langfuse-trace/`（`.claude/skills` 是指向
`.agents/skills` 的软链，两套运行时自动同享）：

- `bin/lf`：python3 标准库单文件 CLI，零第三方依赖；子命令 `health / whoami / ls / get / tree / obs / otel`，
  `tree` 按 `parentObservationId` 建树并打印类型、耗时、模型、token；退出码 0/2/3/4/5 分别对应
  成功/用法/认证/不可达/未找到，子智能体可据此判定而不必解析文案。
- 凭据口径与本仓既有脚本一致：`LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY`（其次本机秘密文件、
  再次 `kubectl` 读 secret）；密钥永不打印、不入库。
- 默认 host = 公网只读面 `https://otel.ponyjob.top`（契约：只放行 `Method(GET|HEAD)` + 6 条只读路径，
  见 cluster-infra `manifests/observability/otel-edge/45-langfuse-read-route.yaml`）；需要走集群内
  Service 时用 `--host` 覆盖，与 `check-langfuse.sh` 的 `LANGFUSE_SVC` 口径不冲突。
- 与 `check-langfuse.sh` 的分工：前者是**健康门禁**（UNKNOWN ≠ PASS，供 `trace-audit-loop` 的 collect
  阶段判语义轨是否活着），本技能是**明细取证**（按 id 取树）。不合并：门禁需要稳定的机器判定，
  取证需要灵活的查询面，混在一个脚本里会让门禁随查询需求漂移。

## Alternatives considered

1. **扩展现有 `check-langfuse.sh`**：它绑定集群内 Service 与单一「有没有新 trace」判定；加检索/建树会把
   门禁脚本变成通用客户端，退出码语义（reachable/unauthorized/no-credentials）随之模糊。
2. **只装全局 `~/.agents/skills/`**：本机可用，但仓库克隆到别的机器就丢能力——与「克隆即用」冲突；
   全局安装保留，作为本机跨仓复用的补充，而非唯一入口。
3. **每次手写 curl + jq**：查询串/字段名反复重建，无退出码契约，子智能体无法机器判定，且容易把
   凭据写进命令行历史。
4. **引入 Langfuse 官方 SDK**：多一个第三方依赖与版本漂移面，且凭据处理要跟着 SDK 走；当前只需
   6 个只读端点的 HTTP 调用，标准库足够。

## Consequences

- 本仓新增一条对**公网只读面**的依赖：对方只放 GET，写面与 UI 不可达；对方路由被撤时 `lf` 会以
  exit 4/5 明确失败，不会静默降级。
- 项目密钥轮换要同时更新本机环境（或秘密文件），影响 `check-langfuse.sh` 与本技能两处——同一份 key，
  不设第二套。
- 技能随仓库走，克隆即用；`install.sh` 幂等且拒绝覆盖，升级需显式 `--force`。
- `trace-audit-loop` 的 collect 阶段仍用 `check-langfuse.sh` 做门禁；需要按 trace 取证据时改调
  `lf tree <id>`（本轮不修改该 loop 的脚本，属后续按需演进）。

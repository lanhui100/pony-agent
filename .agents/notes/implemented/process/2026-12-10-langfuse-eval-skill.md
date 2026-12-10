# Agent Note: 引入 langfuse-eval 技能（评估闭环的写侧）

Status: implemented

## Problem

本仓已有 `langfuse-trace`（只读：按 trace_id 取思考树）与 `scripts/observability/check-langfuse.sh`
（健康门禁）。评估闭环还缺**写侧**：把任务集、实验 run 与 L1/L2 打分写进 Langfuse。手工 `curl`
拼这些调用有三个稳定问题——字段形状易错（CATEGORICAL 的 `value` 要传分类标签字符串、BOOLEAN 要
`1/0` 数字）、幂等不可靠（`POST /score-configs` 同名会**重复创建**配置）、失败只有 HTTP 码没有
可判退出码（子智能体无法分支）。

## Decision

把 `langfuse-eval` 技能装进本仓 `.agents/skills/langfuse-eval/`（`.claude/skills` 是软链，两套运行时
同享），四件套与只读技能同构：`bin/lf-eval`（python3 标准库单文件）、`SKILL.md`、`install.sh`、`README.md`。

- 子命令：`dataset ls|create|pull|add`、`run bind|ls`、`score push|batch|config-sync`；退出码
  `0/2/3/4/5`（成功/用法/认证/不可达/未找到）。
- 凭据：与只读技能同一套三级链（`LANGFUSE_PUBLIC_KEY`/`LANGFUSE_SECRET_KEY` → 本机秘密文件 →
  `kubectl` 读 secret），永不打印、不入库。
- 写入口：**默认走集群内 Service**（CLI 用 `kubectl get svc langfuse-web` 解析 ClusterIP）；
  跨机场景才用 cluster-infra 侧的独立鉴权网关 `https://otel.ponyjob.top/eval`（**默认关闭**，
  由 `toggle-langfuse-eval-route.sh --enable` 显式翻闸，授权 = tailnet/集群网段 `ipAllowList` + 项目 key）。
- 只读面红线不动：`langfuse-trace` 仍只走 `GET/HEAD` 白名单路由，本技能不提供读 trace 的路径。

- **用户面一个入口**：`lf trace …` → `bin/lf-trace`（只读）、`lf eval …` → `bin/lf-eval`（写入）、
  `lf health` 依次检查两者。门面只做 exec 转发、不合并实现——只读侧代码里不存在写子命令，因此
  `lf trace` 结构上不可能写 Langfuse。只读 CLI 由 `bin/lf` 更名为 `bin/lf-trace`，名字让位给门面。

## 后续变更（2026-12-10）：技能解耦 + 写面 Token 网关

- 两个技能不再调用 `kubectl`、不再读 `/etc/cluster-infra-secrets`，也不再默认指向集群内 Service：
  凭据走 env → `LANGFUSE_CREDENTIALS_FILE` → `~/.config/langfuse/credentials`，
  host 走 `--host` → `LANGFUSE_TRACE_HOST`/`LANGFUSE_EVAL_HOST` → `LANGFUSE_HOST` → 公网默认。
  克隆到任何机器都可用（写面另需 `LANGFUSE_EVAL_TOKEN`）。
- 写面鉴权从"网络层 ipAllowList"改为"`X-Eval-Token` + forwardAuth 网关"（网关命中后回注项目 key），
  因此不再要求调用方在 tailnet 内。**Token 等同该项目 6 组写路径的权限**，按密钥强度保管与轮换。
- 决策真源：cluster-infra `.agents/notes/implemented/architecture/2026-12-10-langfuse-skills-decoupling-and-token-gateway.md`。

## Alternatives considered

1. **在 `langfuse-trace` 里加写子命令**：该技能的 SKILL.md 明确承诺「不提供任何写子命令」，
   合并等于把只读红线降级成口头约定。否决。
2. **引入 Langfuse 官方 SDK**：多一个第三方依赖与版本漂移面，凭据处理要跟着 SDK 走；当前只需 6 组
   HTTP 调用，标准库足够（与只读技能同一取舍）。
3. **直接 `curl` + `jq`**：无幂等、无退出码契约、查询串每次重建。否决。
4. **`config-sync` 直接 POST**：实测会不断产生同名重复配置，把「防字段漂移」的工具变成漂移源；
   改为 GET → 精确比对 → POST/PATCH，同名多条判 `drift` 并 exit 2。

## Consequences

- 评估侧有了机器可判的写入口；`check-langfuse.sh` 仍是健康门禁，两者分工不变（门禁 vs 取证/写入）。
- 依赖 cluster-infra 的写面契约：若跨机跑批，需对方已翻闸且本机在 tailnet 内；否则 `lf-eval` 会以
  exit 4 明确失败，不会静默降级。
- 已知 v3 边界（SKILL.md 有实测表）：`score-config.name` ≤ 35 字符；`PATCH` 不能改 `dataType`、
  不能清空字段、但可 `isArchived`；`GET /v2/datasets?name=` 是模糊匹配，复用判断必须客户端精确比对；
  `health` 打匿名端点，只验连通性（认证失败用 `dataset ls` 验 exit 3）。
- 自测数据无法整体清理（数据集 DELETE = 405），以 `eval-selftest-*` 前缀留痕；重复配置用归档处置。

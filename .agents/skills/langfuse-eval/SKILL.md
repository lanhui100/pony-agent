---
name: langfuse-eval
description: 何时用：要建评估任务集/沉淀用例/绑定实验 run/上报 L1-L2 打分/同步打分项规范时——把 Pony Agent Harness 的评估数据写进 Langfuse（dataset / dataset-item / dataset-run-item / score / score-config）。这是写入面，只走集群内 Service 或独立鉴权的 /eval 网关，绝不走公网只读路由；查 trace 请用 langfuse-trace。
---

# langfuse-eval —— 把评估数据写进 Langfuse（写入面）

## 真相源

- `bin/lf-eval` —— 本技能唯一执行入口（python3 标准库，零第三方依赖）；命令语义以它为准
- `bin/lf` —— **门面命令**：`lf eval <子命令>` 转发到本技能、`lf trace <子命令>` 转发到
  `langfuse-trace`；只做转发、不合并实现（写面与只读面的权限边界不因门面而混同）
- `manifests/observability/otel-edge/50-langfuse-eval-write-route.yaml` —— 公网写入面的契约：
  `/eval` 前缀、`ipAllowList`（tailnet/集群网段）、方法白名单（GET|POST|PATCH）、
  `/eval/api/public/datasets/` 子树豁免；**默认不启用**，是否翻闸由 toggle 脚本显式执行
- `manifests/observability/otel-edge/45-langfuse-read-route.yaml` —— 只读面（`Method(GET|HEAD)`）：
  写请求打到那里只会 405，**不要**把本技能的 host 指向它
- `.agents/skills/langfuse-trace/SKILL.md` —— 只读侧技能；查 trace / 看思考树走它，两边不重叠
- `.agents/skills/README.md` —— 技能五要素契约（本文格式的判据）
- `AGENTS.md` —— 常载命约（凭据零入库、机器可查的承诺要配命令）

## 写入面边界（红线）

本技能是**写**面：能改任务集、实验绑定与打分。

- 只经①集群内 Service（`http://langfuse-web.observability.svc.cluster.local:3000` 或
  `kubectl` 解析出的 ClusterIP）或②`/eval` 独立鉴权网关访问；**绝不**走公网只读路由。
- 不实现 `delete` 子命令：Public API 对数据集/打分项规范无删除口（实测 405）；条目与打分
  即使有异步删除口（202），也属人工处置，不进自动化。
- 自测/压测数据必须用 `eval-selftest-<YYYYmmddTHHMMSS>` 前缀命名，别留无意义垃圾。

## v3 实测 API 事实（`3.225.11`，Basic = 项目 public/secret key）

| 端点 | 方法 | 实测行为 |
|---|---|---|
| `/api/public/v2/datasets` | GET / POST | GET `?limit&page&name`（**name 是模糊匹配**，精确比对要自己做）；POST 同名再发仍 200 并刷新 `updatedAt`（不报错） |
| `/api/public/dataset-items` | GET / POST | GET `?datasetName&limit&page`（库不存在 → 404）；POST `{datasetName,input,expectedOutput?,metadata?,sourceTraceId?}` → 200，带 `id`/`status:ACTIVE` |
| `/api/public/dataset-run-items` | POST | `{runName,datasetItemId,traceId,metadata?}` → 200 `{datasetRunName,datasetRunId,datasetItemId,traceId}`；重复绑定不报错 |
| `/api/public/datasets/{name}/runs` | GET | `{data:[{id,name,metadata,datasetId,createdAt}],meta}`（库不存在 → 404） |
| `/api/public/scores` | GET / POST | POST `{traceId,name,value,dataType?,comment?}` → 200 `{id}`；**`value` 的类型由 dataType 决定**（见下） |
| `/api/public/score-configs` | GET / POST / PATCH | POST 同名会**再建一条**（不幂等）；PATCH `/{id}` 可改 `name/description/minValue/maxValue/categories/isArchived`；`dataType` 与 `null` 不可 PATCH（400） |

打分 `value` 的类型约束（踩过的坑，直接照做）：

| dataType | `value` 必须是 | 服务端落库 |
|---|---|---|
| `NUMERIC` | 数字 | 原值 |
| `BOOLEAN` | **数字 1/0**（传 `true` → 400 `expected number`） | `value=1/0`，`stringValue="True"/"False"` |
| `CATEGORICAL` | **分类标签字符串**（传数字 → 400 `expected string`） | 不带 `configId` 时 `value=0` + `stringValue=标签`；带 `configId` 时 `value=分类序号` |

其它实测约束：`score-config.name` 上限 **35** 字符（36 → 400）；服务端**不校验** `dataType`
（传 `TEXT` 也 200），所以白名单校验必须在 CLI 侧；已归档的 config 仍出现在 GET 列表里
（带 `isArchived: true`）。

## 凭据（与 langfuse-trace 同一套三级链，永不打印、零入库）

1. 环境变量 `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY`
2. 本机秘密文件 `/etc/cluster-infra-secrets/observability-secrets`
   （键名 `LANGFUSE_INIT_PROJECT_PUBLIC_KEY` / `LANGFUSE_INIT_PROJECT_SECRET_KEY`；无权限自动降级）
3. `kubectl -n observability get secret observability-secrets -o jsonpath=...`
   （值在 Python 内 base64 解码，密钥不进 argv）

**红线**：任何路径都不得把 key 写进输出、日志、argv 或仓库文件。认证走 HTTP
`Authorization: Basic` 头。排障只看“凭据来源”（`lf-eval health` 会打印 `env` / `file:...` /
`kubectl:...`），不看值。

## host 解析（优先集群内 Service）

`--host` > `LANGFUSE_EVAL_HOST` > `LANGFUSE_HOST` >
`kubectl -n observability get svc langfuse-web -o jsonpath={.spec.clusterIP}` 拼 `http://<ip>:3000` >
`https://otel.ponyjob.top/eval`（公网写面网关，**默认不假设已开启**）。

- `kubectl` 不可用/无权限时静默降级到下一档；`health` 会打印最终 host 与 host 来源。
- 集群内地址（RFC1918/loopback/`*.svc`）**自动绕开** `http_proxy`：本机代理只做 CONNECT 隧道，
  明文 HTTP 转发会直接回 `501 forward_proxy_unsupported`（实测）。公网 host 仍尊重代理环境变量。
- `/eval` 网关用 `ipAllowList`（tailnet/集群网段）做网络层授权，**不改写** `Authorization` 头，
  因此项目 key 能正常透传；日常评估优先走集群内
  Service，不要为了省事把写请求打到只读路由。

## 程序步骤（可复制）

```bash
# 0) 安装（技能目录已在仓库内时可跳过）
bash install.sh                 # → <repo>/.agents/skills/langfuse-eval
bash install.sh --global        # → ~/.agents/skills/langfuse-eval
bash install.sh --help

# 1) 连通性：先确认 host / 凭据来源，再动写
lf-eval health                  # OK langfuse 3.225.11 host=... + 来源三行

# 2) 任务集：建库 → 沉淀用例 → 拉回本地
lf-eval dataset ls --limit 20
lf-eval dataset create eval-regression --description '回归任务集'
lf-eval dataset create eval-regression                 # 已存在 → 复用，exit 0
lf-eval dataset add eval-regression --input '{"q":"2+2"}' --expected '{"a":"4"}'
lf-eval dataset add eval-regression --from-trace <trace_id>   # 把线上失败样本直接沉淀
lf-eval dataset pull eval-regression --json > cases.json      # 分页取全量，喂本地 Runner
lf-eval dataset pull eval-regression --out cases.json

# 3) 实验 run：把每次跑出来的 trace 绑到用例上
lf-eval run bind --dataset eval-regression --run r-20261210T1430 \
  --item <item_id> --trace <trace_id> --meta '{"model":"x"}'
lf-eval run ls eval-regression

# 4) 打分：L1（规则/断言）与 L2（评审）
lf-eval score push --trace <id> --name eval.assert.pass --value true --data-type BOOLEAN
lf-eval score push --trace <id> --name eval.l2.relevance --value 0.8 --data-type NUMERIC \
  --comment 'L2 评审：答非所问'
lf-eval score push --trace <id> --name eval.l2.verdict --value 0 --data-type CATEGORICAL \
  --string-value good          # CATEGORICAL 必须给分类标签
lf-eval score batch --file scores.jsonl        # json 数组或 jsonl，逐条 POST，末尾 ok=/failed=
lf-eval score batch --file scores.json

# 5) 打分项规范：声明式收敛（幂等，可进 CI）
lf-eval score config-sync score-configs.json --dry-run   # 先看将执行的动作
lf-eval score config-sync score-configs.json             # 缺失→建；有差异→PATCH；无差异→unchanged
```

`score-configs.json` 形态（`categories` 仅 CATEGORICAL 用；**省略的字段 = 不校验**）：

```json
[
  {"name": "eval.assert.pass", "dataType": "BOOLEAN", "description": "断言是否通过"},
  {"name": "eval.l2.relevance", "dataType": "NUMERIC", "minValue": 0, "maxValue": 1},
  {"name": "eval.l2.verdict", "dataType": "CATEGORICAL",
   "categories": [{"label": "good", "value": 1}, {"label": "bad", "value": 0}]}
]
```

全局选项 `--host` / `--timeout` / `--json` 放在子命令前后均可。

**退出码语义**（脚本化时按码分支，不要 grep 文案）：

| 码 | 含义 | 常见原因 |
|---|---|---|
| 0 | 成功 | 含 `dataset create` 复用已存在库、`config-sync` 无差异 |
| 2 | 用法或校验失败 | 未知参数、缺 `--input/--from-trace`、`--value` 与 dataType 不匹配、`name` 超 35 字符、`config-sync` 检出漂移（`drift:`） |
| 3 | 认证失败 | 401/403：key 错、吊销、不属于该项目 |
| 4 | 不可达 | DNS/TLS/超时/连接拒绝/5xx、被 `http_proxy` 拦截成 501 |
| 5 | 未找到 | 404：数据集/trace/item 不存在或不属于授权项目 |

## 校准样例（正反成对）

| 场景 | ✅ 正例 | ❌ 反例 | 判定依据（具体事实） |
|---|---|---|---|
| 建库幂等 | `dataset create <name>`，第二次打印「已存在（复用）」并 exit 0 | 直接裸 POST 两次，以为会报错 | 实测同名 POST 仍 200；库名不唯一不可靠，必须先 GET 精确比对 |
| 沉淀失败样本 | `dataset add <ds> --from-trace <trace_id>`，落 `sourceTraceId` | 手抄 trace 的 input 进 `--input` | 用例要能回溯到线上 trace；API 支持 `sourceTraceId`，实测落库 |
| 布尔打分 | `--value true --data-type BOOLEAN`（CLI 归一成 1） | `--value True` 直接进请求体 | 实测 `value: true` → 400 `expected number, received boolean` |
| 分类打分 | `--data-type CATEGORICAL --string-value good` | 传 `--value 1` 当序号 | 实测 `value: 1` → 400 `expected string, received number`；标签字符串才收 |
| 规范同步 | 改文件后 `config-sync` 连跑两次：第二次全 `unchanged` | 每次直接 POST 同名 config | 实测 POST 同名会再建一条（不幂等）；PATCH 才是收敛手段 |
| 规范漂移 | 检出 `drift:` → exit 2，人工 PATCH `{"isArchived":true}` 归档多余项后重跑通过 | 让脚本“自动挑一条最新的用” | 实测归档项带 `isArchived:true` 且不再计入漂移；挑哪条是人的决定 |
| 删除 | 不做，交人工 | 想 `dataset delete` 清场 | 实测 `DELETE /v2/datasets/{name}` 与 `/score-configs/{id}` 均 405 |
| 凭据 | 让 `lf-eval` 自己解析，排障只看来源标签 | 把真实 key 写进脚本 / README / 命令历史 | 仓库内 `grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}"` 必须 0 命中 |
| 走哪条面 | 集群内 Service 或 `/eval` 网关 | 把写请求指向 `https://otel.ponyjob.top`（只读面） | 只读面 `Method(GET|HEAD)`，POST 到那里是 405 |
| 自测数据 | 一律 `eval-selftest-<ts>` 前缀 | 随手建 `test` / `tmp` 库 | Public API 无删除口，垃圾清不掉 |

## 验证 + 报告格式

写完一批评估数据后，按下面格式回给消费者（缺项写 `-`，不编造）：

```
dataset   <name>  items=<n>  id=<dataset_id>
run       <run_name>  id=<run_id>  bound=<n>
score     <trace_id>  <metric>=<value>  dataType=<dt>  scoreId=<id>
结果      <一句话结论，锚定具体事实，例如“3 条用例已绑到 selftest-run，BOOLEAN 断言 pass=1”>
证据      lf-eval run ls <dataset>（exit 0）；关键行：<复制的 1-2 行>
```

自证命令（技能改动后必须跑）：

```bash
python3 -c "import ast; ast.parse(open('bin/lf-eval', encoding='utf-8').read())" \
  && bash -n install.sh                                  # 语法门禁（不落 __pycache__）
bin/lf-eval health; echo "exit=$?"                            # 期望 0
# 注意：health 打的是匿名 /api/public/health —— 只验连通性，**不验凭据**（错 key 也返回 0）。
# 要验凭据/权限，用 `dataset ls`：错 key → exit 3。
bin/lf-eval dataset pull no-such-dataset; echo "exit=$?"       # 期望 5
bin/lf-eval --host http://127.0.0.1:9 --timeout 2 dataset ls; echo "exit=$?"  # 期望 4
grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}" . ; echo "expect 0 hits"
```

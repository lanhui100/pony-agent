---
name: langfuse-trace
description: 何时用：用户说“查 trace / 看这次为什么这么答 / 打开思考树 / langfuse 里那条链路 / debug 某个 session / 这条请求花了多少 token / 这个 turn 为什么失败 / 把 trace 和 Tempo 对上”时——需要从 Langfuse 取真实 trace、observation 树、token 与状态，而不是凭日志猜。只读查询，绝不写 Langfuse。
---

# langfuse-trace —— 从 Langfuse 读真实链路（只读）

## 真相源

- `bin/lf-trace` —— 本技能唯一执行入口（python3 标准库，零第三方依赖）；命令语义以它为准
- `bin/lf` —— **门面命令**：`lf trace <子命令>` 转发到本技能、`lf eval <子命令>` 转发到
  `langfuse-eval`；只做转发、不合并实现，因此 `lf trace` 永远不可能发出写请求
- `manifests/observability/otel-edge/45-langfuse-read-route.yaml` —— 公网只读面的契约：
  白名单路径、`Method(GET|HEAD)` 约束、限流、复用证书；改路由前先读它
- `.agents/skills/README.md` —— 技能五要素契约（本文格式的判据）
- `AGENTS.md` —— 常载命约（凭据零入库、机器可查的承诺要配命令）

## 凭据（只读、永不打印、零入库）

解析顺序（`lf` 内部固定，无需手动拼；四档全在本机，不依赖任何集群对象）：

1. 环境变量 `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY`
2. `LANGFUSE_CREDENTIALS_FILE` 指向的文件
3. **工作目录 `.env`**（从 cwd 向上最多 3 层，近者优先）——沙箱/临时容器首选
4. `${XDG_CONFIG_HOME:-$HOME/.config}/langfuse/credentials`

第 3 档是为**没有 `$HOME`（或不可写）的沙箱**准备的：虚拟容器里往往只有一个工作目录，
把凭据写在 `<cwd>/.env` 即可，无需创建家目录。只读 `LANGFUSE_*` 键，**不 source** 文件、
不把其余变量灌进进程环境。`.env` 命中后仍照常校验权限（组/其他可读只警告）。

文件格式：每行 `KEY=VALUE`，允许 `#` 注释与空行：

```ini
# ~/.config/langfuse/credentials
LANGFUSE_PUBLIC_KEY=pk-lf-...
LANGFUSE_SECRET_KEY=sk-lf-...
```

键名也兼容旧形态 `LANGFUSE_INIT_PROJECT_PUBLIC_KEY` / `LANGFUSE_INIT_PROJECT_SECRET_KEY`。
建议 `chmod 600`：文件对组/其他可读时只打一行 stderr 警告，**不**失败。

**红线**：任何路径都不得把 key 写进输出、日志、argv 或仓库文件。认证走 HTTP
`Authorization: Basic` 头，不用 URL userinfo。排障时只看“凭据来源”
（`lf health` / `lf whoami` 会打印 `env` 或 `file:<path>`），不看值。

## 程序步骤（可复制）

```bash
# 0) 安装（技能目录已在仓库内时可跳过）
bash install.sh                 # → <repo>/.agents/skills/langfuse-trace
bash install.sh --global        # → ~/.agents/skills/langfuse-trace
bash install.sh --help

# 1) 连通性与身份（先确认链路通，再看数据）
lf health                       # OK langfuse 3.225.11 host=...
lf whoami                       # project / org + 凭据来源

# 2) 找 trace
lf ls --since 24h --limit 20
lf ls --since 7d --session pa_01a25d7b-3813-7c73-9c6d-141f44c20fcc
lf ls --from 2026-12-09T00:00:00Z --to 2026-12-10T00:00:00Z --name 'pony-agent#turn-2*'
lf ls --env development --tag surface:tui --limit 50
lf ls --limit 3 --json          # 原始 API JSON（排字段用）

# 3) 看一条 trace
lf get <trace_id>               # 摘要：name/env/session/tags/latency/cost/obs 数
lf tree <trace_id>              # 调用树：类型/名称/耗时/模型/token/level/statusMessage
lf obs <trace_id>               # 扁平列表（按 startTime 升序，带 parent）
lf otel <trace_id>              # OTel trace id（联动 Tempo 查询）

# 4) host 覆盖：环境无关，指哪打哪（默认公网只读入口）
lf --host http://127.0.0.1:3000 ls --limit 3        # 本机 / SSH 隧道转发到任意 Langfuse
LANGFUSE_TRACE_HOST=https://langfuse.example.com lf health
LANGFUSE_HOST=https://langfuse.example.com lf health   # 与 langfuse-eval 共用的通用变量
```

全局选项 `--host` / `--timeout` / `--json` 放在子命令前后均可。

host 解析顺序：`--host` > `LANGFUSE_TRACE_HOST` > `LANGFUSE_HOST` > 默认公网入口
`https://otel.ponyjob.top`（只读面）。`lf health` 会打印最终 host、host 来源、凭据来源与
代理策略。私有地址（loopback / RFC1918 / `*.local` / 无点主机名）自动绕开 `http_proxy`；
公网 host 仍尊重 `http_proxy` / `https_proxy` 环境变量。

**退出码语义**（脚本化时按码分支，不要 grep 文案）：

| 码 | 含义 | 常见原因 |
|---|---|---|
| 0 | 成功 | — |
| 2 | 用法错误 | 未知参数、缺凭据、`--limit` 越界、`--host` 无 scheme |
| 3 | 认证失败 | 401/403：key 错、吊销、不属于该项目 |
| 4 | 不可达 | DNS/TLS/超时/连接拒绝/5xx、被 http_proxy 拦截 |
| 5 | 未找到 | 404：trace id 不存在或不属于授权项目 |

## 校准样例（正反成对）

| 场景 | ✅ 正例 | ❌ 反例 | 判定依据（具体事实） |
|---|---|---|---|
| 回答“这次为什么这么答” | `lf tree <id>` 后按 `GENERATION llm.chat` 的 model/token 与 `TOOL` 节点的 `statusMessage` 解释 | 只说“看日志像是工具失败了” | 树里有 `level=ERROR msg=child_not_allowed...` 这条具体事实；日志没有 |
| 找 trace | `lf ls --since 24h --session <id>` 精确到会话 | `lf ls --limit 100` 再人工翻 | 目标 trace 的 `sessionId` 可从 get 摘要直接读出，一次命中 |
| 时间窗 | `--since 90m` 或 `--from/--to` ISO8601 | 传 `--since 1.5h` | 解析器只认 `<数字><s|m|h|d>`；`1.5h` 直接 exit 2 |
| 联动 Tempo | `lf otel <id>`，有 metadata 键则用它，无则回退 trace id 并在 stderr 说明 | 假定 Langfuse id ≠ OTel id | 实测 v3.225.11 的 trace metadata 无 `otel_trace_id`，两者同源 |
| 凭据 | 让 `lf` 自己解析，排障只看来源标签 | 把真实 key 写进脚本 / README / 命令历史 | 仓库内 `grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}"` 必须 0 命中 |
| 写入面 | 只用 GET 子命令 | 想“顺手 POST 一条测试 trace” | `POST /api/public/traces` 是遗留写入口（实测 200），公网路由已按 method 封死 |

## 验证 + 报告格式

完成一次查询后，按下面格式回给消费者（缺项写 `-`，不编造）：

```
trace   <id>  name=<name>  env=<env>  session=<sid>
latency <x>s  tokens in/out=<i>/<o>  model=<model>
结果    <一句话结论，锚定树里的具体节点/状态>
证据    lf tree <id>（exit 0）；关键行：<复制的 1-2 行>
otel    <otel_trace_id 或“同 trace id”>
```

自证命令（技能改动后必须跑）：

```bash
python3 -m py_compile bin/lf-trace && bash -n install.sh
bin/lf-trace health; echo "exit=$?"          # 期望 0
bin/lf-trace get <不存在的 id>; echo "exit=$?" # 期望 5
grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}" . ; echo "expect 0 hits"
```

`lf` 只读：不提供任何写子命令；新增命令前必须确认目标 API 在 v3 无 POST 语义
（详见路由清单头部「维护红线」）。

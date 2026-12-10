# langfuse-eval

把 Pony Agent Harness 的评估数据写进 Langfuse v3 的单文件 CLI 技能（python3 标准库，零依赖）：
任务集（dataset）、用例（dataset-item）、实验 run 绑定（dataset-run-item）、L1/L2 打分（score）、
打分项规范同步（score-config）。

```bash
bash install.sh            # 装到 <repo>/.agents/skills/langfuse-eval
bash install.sh --global   # 装到 ~/.agents/skills/langfuse-eval

bin/lf-eval health
bin/lf-eval dataset create eval-regression
bin/lf-eval dataset add eval-regression --input '{"q":"2+2"}' --expected '{"a":"4"}'
bin/lf-eval dataset pull eval-regression --json
bin/lf-eval run bind --dataset eval-regression --run r1 --item <item_id> --trace <trace_id>
bin/lf-eval score push --trace <id> --name eval.assert.pass --value true --data-type BOOLEAN
bin/lf-eval score config-sync score-configs.json --dry-run

# 门面命令（装了 langfuse-trace 时可用；只转发，不合并实现）
bin/lf eval dataset ls
bin/lf trace tree <trace_id>
bin/lf health                 # 依次检查两者连通性
```

- 这是**写入面**：host 解析顺序 `--host` > `LANGFUSE_EVAL_HOST` > `LANGFUSE_HOST` >
  集群内 Service（kubectl 解析 `langfuse-web` ClusterIP）> `https://otel.ponyjob.top/eval`（默认不假设开启）。
  绝不走公网只读路由（那里 `Method(GET|HEAD)`，写请求只会 405）。
- 凭据：`LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` → `/etc/cluster-infra-secrets/observability-secrets`
  → `kubectl -n observability get secret observability-secrets`。密钥永不打印、永不入库。
- 集群内地址自动绕开 `http_proxy`（本机代理只做 CONNECT，明文 HTTP 会被拦成 501）。
- 无 delete 子命令：Public API 不支持删除数据集/打分项规范（405）。
- 退出码：0 成功 / 2 用法或校验失败（含 `config-sync` 检出 `drift:`）/ 3 认证 / 4 不可达 / 5 未找到。
- 完整契约、v3 实测 API 事实与校准样例见 `SKILL.md`。

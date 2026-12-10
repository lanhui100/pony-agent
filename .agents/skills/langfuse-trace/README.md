# langfuse-trace

从 Langfuse v3 只读查询 trace / observation 树的单文件 CLI 技能（python3 标准库，零依赖）。

```bash
bash install.sh            # 装到 <repo>/.agents/skills/langfuse-trace
bash install.sh --global   # 装到 ~/.agents/skills/langfuse-trace

bin/lf-trace health
bin/lf-trace ls --since 24h --limit 10
bin/lf-trace tree <trace_id>

# 门面命令（装了 langfuse-eval 时可用；只转发，不合并实现）
bin/lf trace tree <trace_id>
bin/lf eval dataset ls
bin/lf health                 # 依次检查两者连通性
```

- 默认入口 `https://otel.ponyjob.top`（只读面，`Method(GET|HEAD)` 限定）；`--host` 或
  `LANGFUSE_HOST` 可覆盖，直连集群内 Service 用 `--host http://10.43.11.9:3000`。
- 凭据：`LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` → `/etc/cluster-infra-secrets/observability-secrets`
  → `kubectl -n observability get secret observability-secrets`。密钥永不打印、永不入库。
- 退出码：0 成功 / 2 用法 / 3 认证 / 4 不可达 / 5 未找到。
- 完整契约与校准样例见 `SKILL.md`。

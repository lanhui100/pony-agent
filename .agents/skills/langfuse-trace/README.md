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

- 环境无关：默认入口 `https://otel.ponyjob.top`（只读面，`Method(GET|HEAD)` 限定）；
  覆盖顺序 `--host` > `LANGFUSE_TRACE_HOST` > `LANGFUSE_HOST` > 默认，
  例：`bin/lf-trace --host http://127.0.0.1:3000 health`。
- 凭据（四档，全在本机）：`LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` →
  `LANGFUSE_CREDENTIALS_FILE` 指向的文件 → 工作目录 `.env`（向上最多 3 层，沙箱首选）→
  `${XDG_CONFIG_HOME:-$HOME/.config}/langfuse/credentials`
  （每行 `KEY=VALUE`，建议 `chmod 600`）。密钥永不打印、永不入库。
- 私有地址（loopback / RFC1918 / `*.local` / 无点主机名）自动绕开 `http_proxy`；
  公网 host 仍尊重代理环境变量。
- 退出码：0 成功 / 2 用法（含缺凭据）/ 3 认证 / 4 不可达 / 5 未找到。
- 完整契约与校准样例见 `SKILL.md`。

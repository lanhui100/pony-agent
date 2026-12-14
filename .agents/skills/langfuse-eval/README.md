# langfuse-eval

把 Pony Agent Harness 的评估数据写进 Langfuse v3 的单文件 CLI 技能（python3 标准库，零依赖）：
任务集（dataset）、用例（dataset-item）、实验 run 绑定（dataset-run-item）、L1/L2 打分（score）、
打分项规范同步（score-config）。

```bash
bash install.sh            # 装到 <repo>/.agents/skills/langfuse-eval
bash install.sh --global   # 装到 ~/.agents/skills/langfuse-eval

bin/lf-eval health
bin/lf-eval --eval-token <网关令牌> health      # 公网写面：或 export LANGFUSE_EVAL_TOKEN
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

- 这是**写入面**，环境无关：host 解析顺序 `--host` > `LANGFUSE_EVAL_HOST` > `LANGFUSE_HOST` >
  `https://otel.ponyjob.top/eval`（默认）。脚本不探测任何集群对象，`--host` 指哪打哪。
  绝不走公网只读路由（那里 `Method(GET|HEAD)`，写请求只会 405）。
- 公网写面要令牌：`LANGFUSE_EVAL_TOKEN` 或 `--eval-token`，设置后每个请求带 `X-Eval-Token`；
  没配时 `health` 打一行 WARN（不阻断本地演练）。
- 凭据（四档，全在本机）：`LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` →
  `LANGFUSE_CREDENTIALS_FILE` 指向的文件 → 工作目录 `.env`（向上最多 3 层，沙箱首选）→
  `${XDG_CONFIG_HOME:-$HOME/.config}/langfuse/credentials`
  （每行 `KEY=VALUE`，建议 `chmod 600`）。密钥永不打印、永不入库。
- 私有地址（loopback / RFC1918 / `*.local` / 无点主机名）自动绕开 `http_proxy`；
  公网 host 仍尊重代理环境变量。
- 无 delete 子命令：Public API 不支持删除数据集/打分项规范（405）。
- 退出码：0 成功 / 2 用法或校验失败（含缺凭据、`config-sync` 检出 `drift:`）/ 3 认证 / 4 不可达 / 5 未找到。
- 完整契约、v3 实测 API 事实与校准样例见 `SKILL.md`。

# 交接说明：ponycli 无头复审链路打通

> **⚠️ 阅后即焚**：本文是一次性交接快照，**不是事实真源，也不是决策记录**。
> 决策真源见 `.agents/notes/implemented/` 下 `bug-fix/2026-12-13-pr-review-stdout-flood-enobufs.md`
> 与 `process/2026-12-13-pr-review-workflow-fail-closed.md`（后者在 PR #261）。
> 读完请直接删除本文件（`git rm docs/handoff/2026-12-14-ponycli-headless-review-handoff.md`），
> 不要把它当作长期文档维护。

**写于** 2026-12-14 ／ **对应 PR** #255（修复）＋ #261（fail-closed，待合）／ **账本** `B1797171571258`、`B1797172730326`

---

## 1. 一句话现状

链路本身已通（secrets 已配、两个真 bug 已修、模型路由已切），但**门禁还没真正闭环**：
复审检查不在 required status checks 里，红着也能合；且 PR #255 自己的复审天然是红的。

---

## 2. 背景：为什么之前「跳过」

新增的 `ponycli-review` job 靠 step 级 `configured` 判断决定是否执行：

```yaml
if: steps.secrets_check.outputs.configured == 'true'
```

`PONYLLM_GATEWAY_URL` / `PONYLLM_API_KEY` 任一缺失 → `configured=false` → 打印
`skipping ponycli headless review.` 并 **exit 0**。GitHub 把整条检查记成 `success`——
这就是「跳过」的真相：不是被 secrets 卡死，而是**没密钥时它装成通过**（假绿，PR #261 正在改为 fail-closed）。

---

## 3. 已落地的配置（现状快照）

| 类型 | 名称 | 值 / 说明 |
|---|---|---|
| Secret | `PONYLLM_GATEWAY_URL` | `https://tokens.ponyjob.top`（2026-12-13 配置） |
| Secret | `PONYLLM_API_KEY` | 网关生产签发的推理密钥，id `ci-pr-review-pony-agent`，scope `inference` |
| Variable | `PONY_REVIEW_MODEL` | `workbuddy/deepseek-v4.1-flash`（绕过不稳的 `deepseek-free`） |

- 密钥明文**只存在于 GitHub Secret**，网关侧仅存哈希；本仓任何文件都不含密钥。
- 轮换方式：网关吊销旧 key → `gh secret set PONYLLM_API_KEY` → 跑一次复审确认。

---

## 4. 踩过的三个坑（错误 → 根因 → 修复）

### 坑 1：ENOBUFS —— 复审在真网关上首跑即死

```
[pr-review FAIL-CLOSED] 启动 ponycli 失败（.../target/debug/ponycli）：spawnSync ... ENOBUFS
```

- **根因**：`scripts/pr-review.mjs` 用 `spawnSync(..., { maxBuffer: 16 MiB })` 缓冲 `ponycli --output-format jsonl` 的整个 stdout。
  实测单次审核 stdout 体量：小 diff（1 文件 / 6 KB）**24.6 MB**，中等 diff（7 文件 / 59 KB）**53.5 MB**——
  事件流逐条回放完整工具结果，与模型、与 diff 大小都弱相关。
- **判据**：审核结论的唯一真源是 `--result-json` 封套（`pony.headless.result.v1`），stdout 对判定零贡献。
- **修复**：`stdio: ["ignore", "ignore", "pipe"]` + `maxBuffer` 降到 4 MiB 只约束 stderr（stderr 保留，因为它是失败时唯一线索）。
- **回归护栏**：`scripts/pr-review.spec.mjs` 用例 8j —— mock ponycli 先喷 24 MB stdout 再落封套，断言仍 `exit 0`。

### 坑 2：Build ponycli 必挂 dbus

```
Package dbus-1 was not found  （libdbus-sys build.rs panic）
```

- **根因**：`pr-review.yml` 的 review job 从没装 Linux 系统依赖；`ci.yml` 两处 rust job 早就装了 `libdbus-1-dev libssl-dev pkg-config`，新 job 漏抄。
  后果是「secrets 齐了、review 步骤永远跑不到」。
- **修复**：按 `ci.yml` 逐字补齐 `apt-get install`，同一 `configured` 条件，未配密钥时零额外耗时。

### 坑 3：模型路由与稳定性

- `deepseek-flash`：`magpie knows no model "deepseek-flash"`（网关无此路由）。
- `deepseek-free`：能通但不稳，SSE 取不到文本 / 超时频发。
- **修复**：不改进 workflow 默认值，用仓库变量 `PONY_REVIEW_MODEL=workbuddy/deepseek-v4.1-flash` 覆盖；实测 142 s 出 `pass: true`。

---

## 5. 验证证据

| 项 | 结果 |
|---|---|
| `node scripts/pr-review.spec.mjs` | `ALL PASS`（0.7 s，含 8j 洪泛用例） |
| 本地真网关审核 | 142 s，`pass: true`，Markdown 摘要正常产出 |
| CI run `49122834095` | `Check gateway secrets availability` 已走到 `configured=true`（不再打印 skipping） |
| 同 run 的 review 步骤 | 仍 `ENOBUFS` → `exit_code=2` → `blocked merge`，**这是预期红**，见下 |

**为什么 PR #255 自己复审红是「设计使然」**：workflow 故意从 **base 提交**里取 `scripts/pr-review.mjs`
当裁判，防止 PR 篡改自己的门禁。所以 #255 跑的是 `main` 上的旧脚本（会缓冲 stdout），必然 ENOBUFS。
**合并之后**，后续 PR 的 base 就带修复版脚本，红转绿。这一点必须用一个空跑 PR 复核，别只看 #255。

---

## 6. 遗留事项（按优先级）

1. **PR #255 待人工合并**：命中红线路径（`scripts/pr-review*`、`.github/workflows/**`），已打 `needs-human-approval`，需人点 Merge。
2. **合并后空跑复核**：开个只改一行注释的小 PR，确认 `ponycli Headless Review` 变绿并贴出 review 评论。这是本链路的**唯一终验**。
3. **门禁未闭环（重要）**：仓库 ruleset 的 required status checks 只有 `verify` / `governance` / `release-check`，
   `ponycli Headless Review` **不在其中** → 复审红了照样能合入，fail-closed 只是「形式上的红」。
   要真拦，需把它加进 required checks（这一步改的是分支保护，不是代码，未做）。
4. **PR #261 与 #255 同改 `pr-review.yml`**：前者把「缺密钥」从 skip 改成 fail-closed。两者需按序落地并 rebase，避免互相回退。
5. **workflow 默认模型仍是 `deepseek-free`**：`PONY_REVIEW_MODEL` 缺失时会回退到它，而它不稳。建议把默认值直接改成稳定模型，别依赖变量。
6. **密钥轮换策略缺失**：生产密钥无过期机制，目前靠人工。至少记下「谁签的、怎么吊销」。
7. **本机噪声未治**：`~/.pony-agent/cli-state/cli-sessions.json` 已 25 MB，ponycli 每次启动回放 `loading sessions` + `startup_deferred_repair`，
   曾把 `run.stderr` 前 500 字符挤满、真失败原因被淹没。属另一条缺陷面。
8. **PR 队列待收**：#257–#261 为各批对抗审核修复，并行 open；本机 `main` 也落后 `origin/main`，收口时注意 rebase。

---

## 7. 复现与自检命令

```bash
# 秒级脚本回归（含 24MB stdout 洪泛用例）
node scripts/pr-review.spec.mjs

# 本地真网关跑一次审核（需 PONYLLM_GATEWAY_URL / PONYLLM_API_KEY）
PONY_REVIEW_USE_GATEWAY=1 PONY_REVIEW_MODEL=workbuddy/deepseek-v4.1-flash \
  node scripts/pr-review.mjs --base origin/main --head HEAD --ponycli-bin target/debug/ponycli \
  --out-json /tmp/pr-review-result.json --out-markdown /tmp/pr-review-comment.md

# 看某次 CI 是否真的跑了复审（而不是跳过）
gh run view <run-id> --log | grep -E 'configured=|FAIL-CLOSED'

# 当前配置快照
gh secret list && gh variable list
```

---

## 8. 涉及文件

| 文件 | 改动 |
|---|---|
| `scripts/pr-review.mjs` | stdio 丢弃 stdout，stderr 留诊断（坑 1） |
| `scripts/pr-review.spec.mjs` | 新增 8j 24 MB 洪泛回归 |
| `.github/workflows/pr-review.yml` | 补 Linux 系统依赖（坑 2） |
| `.agents/notes/implemented/bug-fix/2026-12-13-pr-review-stdout-flood-enobufs.md` | 决策记录（坑 1＋2） |
| `.agents/notes/implemented/process/2026-12-13-pr-review-workflow-fail-closed.md` | 决策记录（PR #261） |

---

**最后一次提醒：读完删掉本文件。**

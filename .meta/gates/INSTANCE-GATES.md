# 实例门登记（本仓自有；不属框架骨架文件）

> 为什么单独一个文件：`.meta/gates/README.md` 在 ponygo 的 `UPGRADE_UNIVERSE` 内（逐字节锁定），
> 往里追加实例门会让 `ponygo upgrade --check` 长期报漂移（实测 rc=1）。框架 README 只登记 A1–A9；
> 实例门与「承诺 → 命令」写在这里，既不制造骨架漂移，也不把门禁藏进无人看的地方。

| 门 | 脚本 | 负样本 spec | 接线 | 退出语义 |
|---|---|---|---|---|
| backlog 账本门 | `.meta/gates/backlog-gate.sh` | `.meta/gates/backlog-gate.spec.sh` | pre-commit（哨兵块之外）+ `ponygo-governance.yml` + `npm run verify`（`backlog:gate`） | 0 放行 / 非零拒绝；账本缺失 → 明确跳过；v2 过渡期只读兼容放行（NOTE）；布局不一致（有 log 缺 MODEL）→ 拒绝；无 `node` → 拒绝 |
| 临时产物卫生门 | `.meta/gates/scratch-hygiene.sh` | `.meta/gates/scratch-hygiene.spec.sh` | `.github/workflows/ponygo-governance.yml` 的 governance job（CI 单点；本地 pre-commit 不跑，秒级预算留给 A1） | 0 放行 / 非零拒绝 |

## 实例卫生门 scratch-hygiene.sh 的覆盖边界

常载命约 7「临时产物统一下沉」的机械看守，只拦三类可判违例（`.scratch/` 被 Git 跟踪 / 根 `.gitignore` 缺
`.scratch/` 声明 / 发布安装链引用 `.scratch`）；「平铺在源码旁」是 review 项，门不覆盖。

## 实例门禁 git-guard.mjs（本地守卫 + 自检）

多会话并发 git 契约的本地执行点：暂存卫生（产物目录 / 二进制 / 20MB / 尾随换行 / 敏感信息）、pre-push 纪律（禁直推 `main`、禁改写远端既有历史、分支名 `^<类型>/`）、commit-msg 规范（Conventional Commits）。

- 实现：`scripts/git-guard.mjs` —— Node 单实现，三平台一致生效。
- 退役：`scripts/git-guard.ps1` 已删。它被 `if command -v pwsh` 包住，Linux/macOS 上整段静默跳过（缺陷记录见 `docs/audit/engineering-quality-audit-2026-11-01.md:122`）。
- 挂载：`.githooks/{pre-commit,pre-push,commit-msg}`（`core.hooksPath=.githooks`）。
- 自检：`bash scripts/git-guard.spec.sh`（= `npm run git:guard:selftest`，含正负样本断言；隔离在 mktemp 临时仓库内，不触碰真实 `.git`）。
- 接线：`npm run verify` 首段 + `.github/workflows/ponygo-governance.yml` 的 `governance` job。
- 决策真源：`.agents/notes/implemented/process/2026-11-18-multi-session-git-contract.md`。

> 迁移说明（2026-11-30）：本节原先写在 `.meta/gates/README.md`（`UPGRADE_UNIVERSE` 内、逐字节锁定），
> 每次 `ponygo upgrade apply` 都会把它抹掉并重新制造 2.1 漂移。按本文件开头的纪律迁到这里。

## 承诺 → 非零退出命令

| 承诺 | 命令 | 命中判据 |
|---|---|---|
| 账本记录合法且跨归档/租约对账干净 | `bash .meta/gates/backlog-gate.sh` | `lint`（批次头/事件结构/时间单调/fold 不变量/状态字段合法性/租约-状态互斥/ID 唯一）+ `doctor`（ID 重复/孤儿租约/租约-状态互斥/归档清单）+ `verify-archive`（归档批次 sha256 封存） |
| 门自己会拒绝非法样本 | `bash .meta/gates/backlog-gate.spec.sh` | P1–P5 放行（v3 单批次 / 双批次并集 / v2 过渡 / 合法依赖边 + dispatch 链式分层与全 backlog 只读快照 / 在飞依赖进 blocked）+ N1–N12（批次头缺失 / 未知事件 / v2 缺 fingerprint / 归档被改动 / 归档未入清单 / 锁存而记录非 in_progress / 有 log 缺 MODEL / 无 node / 依赖悬空 / 依赖成环 / 依赖自引用 / dispatch --apply）+ H（pre-commit 接线：门在场放行 / 门缺失 fail-closed） |
| 临时产物不进版本库、不驱动发布链 | `bash .meta/gates/scratch-hygiene.sh` | `.scratch/` 被 Git 跟踪 / 根 `.gitignore` 缺 `.scratch/` 声明 / 发布安装链引用 `.scratch` |
| 本地 Git 三层守卫（暂存 / 推送 / 提交信息） | `bash scripts/git-guard.spec.sh` | 正负样本断言隔离在 mktemp 临时仓库内，不触碰真实 `.git` |

## 契约与真源

- 可读契约：`backlog/README.md`（布局/字段/状态机/租约/归档/命令）
- 判定真源：`scripts/backlog.mjs`（`validateRecord` / `lint` / `doctor`）——本目录脚本只编排，不复刻判据
- 诚实边界：spec 只证明「门会拒非法样本」；账本内容真实性靠 review。`doctor` 不解析 git 历史，
  无法识别「同时改记录与高水位」的伪装。
- 本地钩子前提：`git config core.hooksPath .githooks`（git 不克隆该配置；新 clone 跑
  `npm run hooks:install`）。未装配时本地门禁静默失效、CI 仍兜底——这是 git 的机制限制，不是门禁缺陷。

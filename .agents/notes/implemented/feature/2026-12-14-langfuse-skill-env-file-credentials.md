# Agent Note: langfuse 技能支持 `<cwd>/.env` 作为凭据源（沙箱无 $HOME）

Status: implemented

## Problem

`langfuse-trace` / `langfuse-eval` 的凭据链是「env 变量 → `LANGFUSE_CREDENTIALS_FILE` →
`${XDG_CONFIG_HOME:-$HOME/.config}/langfuse/credentials`」。后两档都依赖 `$HOME`：第二档要使用者
先编一个路径并 export，第三档直接落在用户家目录。

虚拟沙箱 / 临时容器里这两条都断：容器往往只有一个可写的工作目录，`$HOME` 不存在或不可写
（`kubectl exec` 进 pod、CI job、一次性 sandbox 都是这个形态）。后果不是"配置麻烦"，而是
**技能在该环境里完全不可用**——报"缺少 Langfuse 凭据"，而使用者其实已经把 key 放在眼前的工作
目录里。这与 [`2026-12-10-langfuse-trace-skill`](../process/2026-12-10-langfuse-trace-skill.md)
确立的"能力随仓库走、克隆即用"直接冲突：能力随仓库走了，凭据却仍钉在家目录。

## Decision

两个 CLI 的凭据链各加一档，落在**工作目录的 `.env`**，插在显式文件之后、用户家目录之前：

1. 环境变量 `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY`
2. `LANGFUSE_CREDENTIALS_FILE` 指向的文件
3. **`<cwd>/.env`**（cwd 起向上最多 3 层，近者优先）—— 沙箱场景的家
4. `${XDG_CONFIG_HOME:-$HOME/.config}/langfuse/credentials`

约束与实现取舍：

- **只读键，不 source**：复用既有 `KEY=VALUE` 解析（`#` 注释、`export ` 前缀、成对引号），
  只挑 `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY`（含 `_INIT_PROJECT_` 旧键名）与
  `LANGFUSE_EVAL_TOKEN`。**不**把文件其余变量灌进进程环境——`.env` 常与业务变量同处，
  注入会静默改变 host / 代理等行为。
- **向上 3 层是有意的宽限**：agent 的 cwd 常在子目录（`src/foo`），只认 `./.env` 会让使用者
  猜"该放哪"；限 3 层避免一路走到 `/` 命中无关文件。
- **优先级不变式**：新增档位**低于**显式指定。一旦 export 或指定 `LANGFUSE_CREDENTIALS_FILE`，
  行为与改动前逐字一致——升级不改变既有部署与既有脚本。
- **`.env` 无 `LANGFUSE_*` 键时降级**（返回 None 继续下一档），不报错、不当凭据：仓库里的
  `.env` 通常只有业务变量，误判成"凭据存在但错"会把排查方向带偏。
- **权限只警告不失败**（沿用既有 0600 建议）。
- `.gitignore` 增加 `.env` / `.env.*`（保留 `.env.example`）：忽略规则是凭据不入库的最后一道机械防线。
- 两个 CLI 各自实现同一逻辑（保持单文件、零依赖、可单独分发）；契约一致性由新增验收脚本双向断言。

## Alternatives considered

1. **只允许 `.env`，删掉家目录档**：破坏已在用本机凭据文件的使用者，且家目录档是"多仓库共享一套
   key"的唯一简洁形态，否决。
2. **自动 source `.env`**（`set -a; . ./.env`）：实现最短，但把文件里所有变量注入进程——包括可能
   覆盖 `LANGFUSE_HOST` / `http_proxy` 的同名键，行为随文件内容漂移、无法机器断言，否决。
3. **把 `.env` 放在最高优先级**：仓库里的 `.env` 会静默压过使用者显式 export 的凭据，排查方向
   被反转（"我明明 export 了"），且升级即改变既有行为，否决。
4. **只在 `LANGFUSE_CREDENTIALS_FILE` 文档里建议指向 `.env`**：零代码改动，但使用者仍须先知道这个
   变量名并在每条命令前 export；沙箱里的 agent 无法自我 bootstrap，问题原样存在，否决。
5. **向上搜到文件系统根 / 直到 git 仓库根**：命中范围过大（`/` 或共享父目录里的无关 `.env`），
   且"git 根"要求目标目录是 git 仓库（沙箱常不是），否决。
6. **新增 `LANGFUSE_ENV_FILE` 专用变量**：多一个名字解决同一问题，与既有
   `LANGFUSE_CREDENTIALS_FILE` 语义重叠，否决。

## Consequences

- 沙箱/容器里只需 `printf 'LANGFUSE_PUBLIC_KEY=…\nLANGFUSE_SECRET_KEY=…\n' > .env` 即可用：
  零 export、零家目录；`lf health` 的"凭据来源"会打印 `file:<path>/.env`，可诊断。
- 机器可查的承诺配了非零退出命令：`bash tests/acceptance/lf_env_creds_test.sh`
  （19 项：命中 / 向上搜索 / 无关键降级 / 两级优先级 / 不注入 / 零泄露 / 负控自证）。
  全部离线：起一个本地 stub HTTP 服务让 `health` 成功，**判据取「凭据来源」行**
  （`env` / `file:<path>` / `none`）而不是退出码——退出码只能回答"有没有拿到凭据"，
  回答不了"拿到的是哪一档"（env 与 .env 同时在场时都是 4，只看退出码的断言恒绿）。
  每个场景对 lf-trace 与 lf-eval 各断言一次（两侧实现单边漂移即红）；
  E8 是负控自证：把 `.env` 档移到最高优先级后，E4 的断言必须变红，否则说明它是假门禁。
- 与 cluster-infra 的同一变更保持同构（那边记于
  `cluster-infra:.agents/notes/implemented/feature/2026-12-14-langfuse-skill-env-file-credentials.md`）；
  两仓 `lf-eval` 版本不同（本仓含 `score-config ls` 等新功能），故本仓按锚点手工移植补丁，
  未整文件覆盖。
- 残余风险（靠 review）：`.env` 与业务变量混放时，使用者可能误以为文件里其它键也生效（文档已写明
  只读 `LANGFUSE_*`）；向上 3 层仍可能命中意外文件——`lf health` 打印的来源路径是唯一可观测抓手。

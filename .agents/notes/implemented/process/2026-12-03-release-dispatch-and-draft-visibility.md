# Agent Note: 发布流水线支持 tag 重放，草稿 release 状态断言改为确定性查询

Status: implemented

配套：[2026-11-09-cli-release-platform-matrix](2026-11-09-cli-release-platform-matrix.md)（发布平台集合不变）、
[2026-12-02-pause-macos-cli-release](2026-12-02-pause-macos-cli-release.md)（同属 release.yml 维护面）。

## Problem

2026-12-03 发 v0.1.208 时 `release-signed-updater`（run `46926073442`）出现两级故障：

1. **草稿状态断言依赖了有可见性延迟的接口**。`build-and-release` 的
   `Create/update draft release…` 步骤先 `gh release create --draft`，再用
   `gh api --paginate repos/<repo>/releases?per_page=100` 轮询「草稿是否已出现」，
   15×3s 后抛 `created draft release v0.1.208 but it never appeared in releases list (45s)`。
   实测（同一 token、同一时刻）：`GET /releases/tags/v0.1.208` → **404**（草稿不挂 tag 路径）、
   `GET /releases?per_page=100` → **查不到该草稿**，而 `GET /releases/<id>` → **200**、
   `gh release view v0.1.208 --json …` → **立即可读**。也就是说草稿确实建成了（id 466633089），
   只是选错了查询面；45s 预算又远小于当时的列表延迟。
2. **失败后没有任何重放出口**。tag `v0.1.208` 已推送，而 `git-guard.mjs` 硬拦「删除/改写远端
   tag」（属正确约束：发布历史不可变），workflow 又只监听 `push: tags`，没有
   `workflow_dispatch`。于是 `gh run rerun --failed` 返回 0 但 run 停在 `queued / attempt 1 /
   jobs=0` 超过 7 小时；`cancel` 返回 409（`Cannot cancel a workflow re-run that has not yet
   queued`），API 删 run 返回 403。整条链路**卡死且无自愈路径**，公开发布停在 v0.1.207。

## Decision

1. `release.yml` 增加 `workflow_dispatch`，输入 `tag`（必填，`type: string`）。重放只允许
   **既有 tag**：新增 `if: github.event_name == 'workflow_dispatch'` 的 fail-closed 门禁，
   校验形如 `vX.Y.Z` 且 `git ls-remote --tags --exit-code origin refs/tags/<tag>` 命中。
2. **单一 tag 真源**：workflow 级 `env.PONY_RELEASE_TAG: ${{ github.event.inputs.tag || github.ref_name }}`，
   脚本内 `$PONY_RELEASE_TAG` / `$env:PONY_RELEASE_TAG` 取值，不再出现裸 `GITHUB_REF_NAME`
   （dispatch 时它是分支名，会静默发错版本）。`concurrency.group` 同口径
   （`release-${{ github.event.inputs.tag || github.ref_name }}`），保证 push 与 dispatch
   落在同一串行组。
3. **checkout 显式切 ref**：`ref: ${{ github.event.inputs.tag || github.ref }}`，
   否则 dispatch 会构建分支尖端而非待发布提交，`preflight` 的 `HEAD ⊆ origin/main`
   与 tag/版本一致性检查都会给出误导性结果。`notify` job 只跑通知脚本、不读源码，豁免。
4. **草稿 release 的解析与断言改为确定性查询**：新增 `Get-ReleaseByTag`（走
   `gh release view`，只有明确 not-found 才返回 `$null`，其余错误一律 throw）与
   `Get-ReleaseById`（走 `GET /releases/<id>`）；创建后立刻取 `databaseId`，后续「资产是否齐」
   全部按 id 查。草稿探测预算从 15×3s 提升为指数退避 `1+2+4+8+15×11 = 180s`。
   `build-and-release` 段内不再出现 `releases?per_page=100`。
5. `tests/pre-flight-release-workflow.spec.ts` 增 6 条回归断言（dispatch 输入、tag 真源唯一、
   并发组、四个构建/校验 job 的 checkout ref、草稿断言不得依赖列表、180s 预算、
   dispatch tag 存在性门禁），把上述四类约束钉成机械可查。

## Alternatives considered

- **只加长轮询预算（45s → 180s）不动查询面**：落选。列表延迟不可预期（实测 45s 未出现，而
  by-id 秒级可见）；把「等一个已知不可靠的信号更久」当成修复，下次照样会红，只是慢一点。
- **用 `GET /releases/tags/<tag>` 作为唯一解析面**：落选。它对草稿恒 404（本次实测），
  会让幂等重跑把已有草稿误判成「不存在」并重复 `gh release create`。
- **允许删 tag 后重推来重放**：落选。破坏「已发布 tag 不可变」这条发布历史不变量，
  且 `git-guard` 的拦截是正确的；重放应当由 CI 入口解决，而不是放宽发布纪律。
- **给 `release.yml` 加 `workflow_call` 由另一个 workflow 调用**：落选。调用方仍需要一条
  手动触发链路，多一层封装只增加理解成本；`workflow_dispatch` 是 GitHub 原生且可审计的入口。
- **失败后由本地手工 `gh release create/upload` 补发**：落选。绕过 preflight 的 secrets/版本递增/
  origin-main 祖先三道门禁，且产物来源不可验证（本地构建 vs CI 构建），违背「发布只从 tag 出」。

## Consequences

- 发布失败后有了明确出口：`gh workflow run release-signed-updater --ref main -f tag=vX.Y.Z`。
  代价是 dispatch 必须保持「只重放既有 tag」的语义——由第 1 条的 ls-remote 门禁机械保证。
- 草稿可见性从「碰运气轮询列表」变成「by-id / gh release view」，最坏等待从 45s 变为 180s，
  但 180s 只在真实异常时消耗，正常路径第一轮即命中（`gh release view` 实测秒级可读）。
- `GITHUB_REF_NAME` 在该 workflow 内不再是 tag 真源；新增步骤必须用 `$PONY_RELEASE_TAG`，
  由静态断言第 2 条守住。
- 未改动：发布平台集合（`linux-x86_64` / `linux-aarch64` CLI + Windows 桌面）、
  `preflight` 的三道既有门禁、`publish-release` 的原子公开语义。

## 本机收据

- `npx vitest run tests/pre-flight-release-workflow.spec.ts` → 21 passed（含新增 7 条）。
- `node scripts/check-cli-release-contract.mjs` → exit 0（发布平台 linux-x86_64 / linux-aarch64）。
- `python3 -c "yaml.safe_load(...)"` 解析 `release.yml`：triggers = push + workflow_dispatch，
  jobs = preflight / build-and-release / build-cli / publish-cli / publish-release / notify。
- 事故现场实测（同一 token，2026-12-03）：
  `GET /releases/tags/v0.1.208` = 404；`GET /releases?per_page=100` 不含该草稿；
  `GET /releases/<id>` = 200；`gh release view v0.1.208 --json databaseId,isDraft` 立即返回
  `{"databaseId":467116096,"isDraft":true}`。
- 重放实测（run 47015881807，dispatch `tag=v0.1.208`）：`preflight` success →
  `build-and-release` 的 `Frontend checks` 挂在 `send-wecom-notification.spec.ts`
  （`expected … to contain 'v0.9.9'`）。根因：workflow 级 `env.PONY_RELEASE_TAG` 被 vitest 子进程继承，
  而 `scripts/send-wecom-notification.mjs` 优先读 `process.env.RELEASE_TAG`，把用例用 argv 传入的
  tag 覆盖了。**故 workflow 级变量改名 `PONY_RELEASE_TAG`**，脚本运行时契约不变，
  在 notify 步骤内由 `RELEASE_TAG: ${{ env.PONY_RELEASE_TAG }}` 显式映射；
  并补一条静态断言禁止顶层 `env` 再出现 `RELEASE_TAG`。

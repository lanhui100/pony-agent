# Agent Note: PR 关闭时自动清理 GitHub Actions 缓存（`pr-cache-cleanup.yml`）

Status: implemented

## Problem

GitHub Actions 单个仓库的缓存配额上限为 10 GB，超过后按 LRU 自动淘汰，且不会在 PR 合并或关闭时立即回收该 PR 作用域下的缓存（需等待 7 天过期或触发 10 GB 淘汰）。`lanhui100/pony-agent` 的缓存占用已接近 10 GB 水位（约 9.69 GB），已合并 PR 遗留的 `refs/pull/<N>/merge` Rust `target/` 缓存可能挤出 `refs/heads/main` 上预热的编译与审核二进制缓存，导致后续主干构建与发版命中率下降。

## Decision

新增 `.github/workflows/pr-cache-cleanup.yml`，在 `pull_request`（`types: [closed]`）触发时异步回收该 PR 的 Actions 缓存：

1. **仅清理 `refs/pull/${PR_NUMBER}/merge`**：精准作用于已关闭 PR 的 merge ref 缓存，绝不触碰 `refs/heads/main`、发版 tag 或任意活跃分支缓存。
2. **跳过 Fork PR**：作业级条件 `if: github.event.pull_request.head.repo.full_name == github.repository`，避免外部 Fork PR 在 `pull_request` 事件下因只读 `GITHUB_TOKEN` 产生无意义的 403 失败告警，同时避免引入 `pull_request_target` 提权面。
3. **最小权限与无代码检出**：仅声明 `permissions: { actions: write }`，不执行 `actions/checkout`，不运行任何 PR 代码；`PR_NUMBER` 通过 `env:` 注入而非 `${{ ... }}` 直接拼接进 shell 脚本。
4. **`ref` 过滤语义与失败回退**：通过 `gh api --paginate "repos/${GITHUB_REPOSITORY}/actions/caches?ref=${PR_REF}&per_page=100" --jq '.actions_caches[].id'` 依赖 GitHub REST API 的精确 `ref` 过滤分页列举；若列表为空直接 `exit 0`；逐条 `DELETE` 时对并发淘汰或已过期导致的单条失败降级为 `::warning::` 并继续清理其余条目，不阻塞或污染主流程。

## Alternatives considered

- **同时删除 `refs/heads/<head_ref>` 分支缓存**：拒绝。PR 关闭未必删除源分支，且源分支名可能被复用或指向长期协作分支；删除 head 分支缓存存在误删活跃分支缓存的风险，而 `refs/pull/<N>/merge` 严格绑定于已关闭的单个 PR。
- **使用 `pull_request_target` 以支持清理 Fork PR 缓存**：拒绝。`pull_request_target` 扩大了安全边界且本仓以同仓 PR 为主，Fork PR 缓存可安全交由 GitHub 7 天默认过期机制回收。
- **依赖定时 Cron 全仓扫描清理缓存**：拒绝。定时全仓扫描需要维护复杂的白名单与保留策略，且存在误删正在运行的 PR 或主干预热缓存的竞态风险；事件驱动按 `refs/pull/<N>/merge` 精准删除更简单、可控。

## Consequences

- **正向收益**：PR 合并或关闭后数秒内即释放其占用的 Actions 缓存空间，降低触顶 10 GB LRU 淘汰概率，保护 `main` 预热缓存命中率。
- **运维与安全影响**：工作流独立异步执行，不阻塞合并与发版链路；即使个别缓存条目已被并发淘汰，仅输出 warning 并汇总 `deleted`/`failed` 计数；无新增外部依赖或密钥。

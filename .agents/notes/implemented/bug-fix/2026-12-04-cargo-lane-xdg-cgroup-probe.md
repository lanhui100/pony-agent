# Agent Note: cargo-lane 的 cgroup 护栏不再因 XDG_RUNTIME_DIR 缺失而静默降级

Status: implemented

## Problem

`scripts/cargo-lane.sh` 自称在 Linux 下默认给构建套 `systemd-run --user --scope`
（`CPUQuota=600%` / `MemoryHigh=8G` / `MemoryMax=10G`），并在日志里打印一行
`[cargo-lane] 护栏：cgroup(...)`。但实际运行时它**一直是降级的**：

```
[cargo-lane] 护栏：cgroup(降级: 无 user-systemd) ionice(idle) timeout=600s test-threads=4 data-dir(isolated)
```

即「构建全程没有任何内存/CPU 上限」。根因是探测条件直接调用
`systemctl --user show-environment`，而在 **agent / CI / 非登录 shell** 里
`XDG_RUNTIME_DIR` 常为空，systemctl 报 `Failed to connect to bus: No medium found`
（注意 **exit code 仍为 0**，只有 stderr 有内容），于是探测判定「无 user-systemd」。

三个放大因素：

1. **降级是静默的**：只有一行中文日志，且与正常护栏日志同一个前缀，扫日志时极易忽略。
2. **断言也没覆盖**：`scripts/cargo-lane.spec.sh` 的 P23/P25 用例用**同一个错误探测式**
   （`systemctl --user show-environment`）作为 SKIP 条件，因此在同一环境下长期
   `SKIP P23 当前环境无 user-systemd` —— 护栏的降级形态没有任何断言看守。
3. **误报放大**：2026-12-04 排查 `memory-guard` 误报时，正是「构建无内存上限」
   叠加共享 session scope 造成的高页缓存，才把一条无辜进程顶成嫌疑对象
   （详见 cluster-infra 的 `2026-12-04-anomaly-scope-anon-not-current`）。

实测对照（本机，同一命令）：

| XDG_RUNTIME_DIR | 结果 |
|---|---|
| 未设 | `cgroup(降级: 无 user-systemd)` |
| `/run/user/1000` | `cgroup(CPUQuota=600%,MemoryHigh=8G,MemoryMax=10G)` |

## Decision

> 承接 [`2026-11-25-build-test-layering-and-workspace-crate-split.md`](../architecture/2026-11-25-build-test-layering-and-workspace-crate-split.md)
> 的 Phase 1「在 Linux 探测 `systemd-run --user --scope`，无 user-systemd 时安全降级」——
> 本条修的是该降级判定**判错了**，不是推翻降级设计本身。

把「user-systemd 是否可用」收敛成 `cargo-lane.sh` 内的 `probe_user_systemd()` 单源函数：

1. **探测前补齐 `XDG_RUNTIME_DIR`**：仅当变量为空、`/run/user/<uid>` 存在且属主为当前用户时
   导出之。补齐只作用于本进程及子进程，**不写 shell profile、不持久化**。
2. **判定顺序**：Linux → `systemd-run` 在 → `systemctl` 在 → 补 XDG → `systemctl --user show-environment` 成功。
   任一不满足才降级。
3. **spec 复用同口径**：`cargo-lane.spec.sh` 顶部做同样的补齐与判定，P23/P25 的 SKIP 条件
   改为 `USER_SYSTEMD_OK`，消除「主脚本修了、断言仍 SKIP」的口径漂移。
4. **新增 P31 回归断言**：`env -u XDG_RUNTIME_DIR` 下必须仍出现 `systemd-run --user --scope`，
   且**不得**出现 `cgroup(降级: 无 user-systemd)`。这把「静默降级」本身变成可判红的事实。
5. **不改任何限额值**：`CPUQuota` / `MemoryHigh` / `MemoryMax` 与 `PONY_BUILD_*` 覆盖语义不变。

验证（本机实测）：

- 负样本（`git show HEAD:scripts/cargo-lane.sh` + `env -u XDG_RUNTIME_DIR`）：
  `cgroup(降级: 无 user-systemd)` —— 复现原缺陷
- 正样本（修复后 + `env -u XDG_RUNTIME_DIR`）：
  `cgroup(CPUQuota=600%,MemoryHigh=8G,MemoryMax=10G)`
- `PONY_BUILD_CGROUP=0`：仍输出 `cgroup(off)`，关闭通道未被破坏
- `bash scripts/cargo-lane.spec.sh`：P23（4 条）/ P25（2 条）**由 SKIP 转 PASS**，P31 新增 2 条 PASS，整体 PASS
- 端到端真跑 `cargo-lane.sh test -p pony-protocol --lib`：exit 0，106 测试通过，
  且 stdout 首行即为 `cgroup(CPUQuota=600%,MemoryHigh=8G,MemoryMax=10G)`

## Alternatives considered

- **只在 CI/agent 入口 `export XDG_RUNTIME_DIR`**：修的是调用方而非机制。任何新入口
  （IDE、手动 shell、其他 worktree、未来 CI runner）都会再次踩中，且没有任何断言看守。
  机制缺陷应落在机制所在处。
- **改用 `sudo systemd-run --system --slice=devguard.slice`（免 sudo 已实测可用）**：
  这是 cluster-infra 侧 `devguard.sh` 的设计意图（兄弟 slice、不占会话配额、不被 oomd 候选），
  长期更正确；但它引入「pony-agent 依赖 cluster-infra 路径 + 需要 sudo」的跨仓耦合，
  且改变的是**隔离位置**而非本次的**探测缺陷**。已单独立项评估，不与本修复混在一起。
- **降级时改为硬失败（fail-closed）**：会让无 user-systemd 的合法环境（容器、纯 CI、
  macOS）直接无法构建。现有 `PONY_BUILD_CGROUP=1` 已提供显式 fail-closed 通道，
  默认 auto 降级是刻意设计。
- **把降级日志提到 WARN 级别或加醒目前缀**：能缓解「看不见」，但不解决「本来能开却没开」。
  本次修好后降级只剩真实场景，日志可读性问题自然收敛。
- **在 spec 里硬编码 `/run/user/1000`**：把环境事实写死进断言，换用户/换机器即失效。
  必须由 `id -u` 派生并校验属主。
- **删除 cgroup 护栏、只靠 load 熔断**：load 熔断看的是整机 load，管不住「单个 lane
  吃 10 GiB 把同 session 的 agent 拖进 swap」这类进程级膨胀（2026-11-23 事故形态）。

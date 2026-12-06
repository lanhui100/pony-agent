# Agent Note: 退役二档零消费探针与示例二进制并迁入非 Tauri 集成测试（B1795831358623）

Status: implemented

## Problem

在完成一档孤立死文件与 `w61_e2e_probe.rs` 清理后，仓内仍残留 7 个零 CI/生产消费的二档探针与示例二进制（参见 [2026-11-28-unused-surface-and-probe-retirement.md](../../proposed/simplification/2026-11-28-unused-surface-and-probe-retirement.md)）：

1. `src-tauri/src/bin/{decision_probe,direct_turn_probe,sse_turn_probe,trace_redteam_probe}.rs`（4 个一次性手工探针，合计 1,577 行，持续占用 `scripts/clippy-baseline-src-tauri.json` 存量配额）；
2. `crates/pony-agent-core/examples/{perf_lazy,perf_probe}.rs`（2 个一次性性能探针）；
3. `crates/pony-agent-core/src/bin/non_tauri_harness.rs`（验证 `HostControlPlane` 脱离 Tauri 运行的端到端脚本，但作为独立 `bin` 长期游离在 `cargo test` 门禁之外）。

## Decision

经人工拍板按推荐方案完成 `B1795831358623` 二档收口（保留活跃门禁二进制 `crates/pony-agent-core/src/bin/conformance.rs` 不动）：

1. **删除 6 个零消费探针/示例**：移除 `src-tauri/src/bin/{decision_probe,direct_turn_probe,sse_turn_probe,trace_redteam_probe}.rs` 与 `crates/pony-agent-core/examples/{perf_lazy,perf_probe}.rs`，同步从 `scripts/clippy-baseline-src-tauri.json` 清理对应 4 个已删文件的基线条目，并更新 `crates/pony-observability/src/otel/mod.rs` 与 `.meta/lints/README.md` 中的旧注释引用。
2. **迁入非 Tauri 集成测试守护**：通过 `git mv` 将 `crates/pony-agent-core/src/bin/non_tauri_harness.rs` 迁入 `crates/pony-agent-core/tests/runtime_suite/non_tauri_harness_test.rs`，改写为 `#[test] fn non_tauri_harness_roundtrip()` 纳入 `runtime_suite` 常规回归。
3. **零残留门登记**：将退役的 7 个符号/路径登记至 `.meta/gates/no-residue.manifest`（覆盖 `src-tauri/` 与 `crates/` 生产树），防止死探针回流。

## Alternatives considered

- **全部保留为独立 `bin` / `example`**：落选。6 个探针既无 CI 消费也无文档入口，持续拖慢 `--all-targets` 编译并维持虚假 Clippy 存量；`non_tauri_harness` 作为独立 `bin` 无法被 `cargo test` 自动守护。
- **把 `non_tauri_harness.rs` 一并直接删除**：落选。该脚本覆盖了 `HostControlPlaneBuilder` 脱离 Tauri 的 sync/stream/graph/workspace/checkpoint 完整闭环，迁入 `runtime_suite` 可零成本转化为持续回归测试。
- **连同 `conformance.rs` 与 24 条 Tauri 悬空 IPC 一起删除**：落选。`conformance.rs` 是活跃门禁二进制不可删；前端 `PermissionElevationCard`/`acp-api` 归属 `B1795831359003`，避免跨发布面耦合。

## Reintroduction conditions

若未来需要重新引入面向真实上游的交互式诊断探针或性能基准，应满足：
1. 作为独立 workspace benchmark（`cargo bench`）或显式登记在 `AGENTS.md` 与 CI 的常驻诊断子命令（如 `ponycli` / `conformance` 子命令）提供，而非散落的匿名 `src-tauri/src/bin/*_probe.rs`；
2. 随 PR 同步提供最小自检或 CI 覆盖，避免再次演变为零消费死二进制。

## Consequences

- `src-tauri` 移除了 4 个零消费二进制与对应 Clippy 基线噪声，`crates/pony-agent-core/examples/` 彻底清空。
- `non_tauri_harness_roundtrip` 成为 `runtime_suite` 自动执行的集成测试，持续守护 `pony-agent-core` 的无 Tauri 独立运行契约。
- `.meta/gates/no-residue.sh` 在生产树强制看守已退役探针零残留。

# T2 交付收据 · 智选机制 Rust/TS 核心修复（executor-rust + Lead 收尾）

- 任务 ID：`task-18048ef2-4cf5-40fe-9d91-3c49487c325b`
- 执行者：`executor-rust`（实现 C8–C11/C13；末轮因上游 429 限流中断，未写完收据与自测）
- Lead 收尾：修复 TS 夹具路径（`import.meta.url` 在 vitest jsdom 下非 file scheme → 改 `path.resolve(process.cwd(), ...)`）；回退 C12（见下）；补跑并记录全部测试收据
- 分支：`fix/audit-p0-p2`

## 修改文件清单

1. `crates/pony-protocol/src/delegation.rs`
2. `crates/pony-provider/src/delegation.rs`
3. `src/stores/providers.ts`
4. `src/stores/__tests__/provider-tier.spec.ts`
5. `tests/fixtures/smart-route-parity.json`（新建）
6. `.dev-team/t2-rust-receipt.md`（本收据）

（`crates/pony-provider/src/config/validation.rs`：C12 尝试后被 Lead 裁决回退，最终无 diff。）

## 契约核对（C8–C13）

| ID | 状态 | 实现位置与摘要 |
|---|---|---|
| C8 | 已完成 | `crates/pony-protocol/src/delegation.rs`：`is_small_param_token`（`^\d+(\.\d+)?b$` 且 0<v≤8.0 → Light）替代枚举表；`large` 加入 Advanced 词表；`chatgpt` 视作 `gpt` 家族（`chatgpt-4/4o/5` 支持）；`gpt-oss-*` → Standard。`src/stores/providers.ts` 的 `isSmallParamToken` / `isGptFamilyToken` / `hasGptMajor` 逐条镜像。 |
| C9 | 已完成 | Rust `is_stripped_note_format_char` 显式枚举 Cf/BiDi（U+00AD、U+061C、U+180E、U+200B-200F、U+202A-202E、U+2060-2064、U+2066-206F、U+FEFF、U+FFF9-FFFB）；TS `STRIPPED_MODEL_NOTE_CHARS_RE` 同集合；TS `[\s\u0085]+` 折叠 U+0085 与 Rust `split_whitespace` 对齐；两端均 ≤60 码点、trim。 |
| C10 | 已完成 | `src/stores/providers.ts`：`delegationPoolAliases(providerId, model, providerName?)` 增加 `providerName/id`、`providerName/model`；`isInDelegationPool` / `toggleDelegationPool` 增加可选 `providerName` 透传。TS 新用例覆盖 legacy `Provider One/model-id` 判定与移除。 |
| C11 | 已完成 | `crates/pony-provider/src/delegation.rs`：`resolve_declarative_target` 未指定 tier 时 `eligible.find(is_preferred).or(eligible.first())`；`render_delegation_pool_context` Guidelines 补说明；`try_global_default_fallback` / `resolve_default_target` 补 doc comment 明示语义；新增单测 `capability_only_delegation_prefers_preferred_model_otherwise_lowest_tier`。 |
| C12 | **已否决回退** | 原审计建议「`active_default_model_selector` 回落首个 provider」会破坏既有安全不变量：`explicit_model_in_pool_never_escapes_to_forbidden_provider` 与 `default_branch_inherits_host_or_falls_back_to_global_default` 转红（无显式默认选择时不得回落全局默认，否则可越过智选池白名单逃逸）。已 `git checkout -- validation.rs` 回退；理由记入契约矩阵与 ADR。 |
| C13 | 已完成 | 新建 `tests/fixtures/smart-route-parity.json`（tier 45 例 + note 12 例）；Rust `smart_route_parity_fixture_matches_rust_tier_and_note`（`include_str!`）与 TS `matches shared smart-route-parity.json fixture for tier and note` 双端读同一夹具。 |

## 验证命令与机审结果（Lead 实测）

| 验证项 | 命令 | Exit Code | 关键输出 |
|---|---|---|---|
| Rust protocol | `bash scripts/cargo-lane.sh test -p pony-protocol --lib delegation` | 0 | `6 passed; 0 failed`（含 parity fixture 测试） |
| Rust provider | `bash scripts/cargo-lane.sh test -p pony-provider --lib delegation` | 0 | `10 passed; 0 failed`（第一次跑出 2 失败→定位为 C12 破坏不变量→回退后 10/10） |
| TS 智选单测 | `npx vitest run src/stores/__tests__/provider-tier.spec.ts` | 0 | `Test Files 1 passed; Tests 8 passed`（第一次夹具路径报非 file scheme → 修复后全绿） |
| 空白 | `git diff --check -- <T2 files>` | 0 | 无输出 |

## 备注

- 共享夹具在 vitest 的 jsdom 环境下 `import.meta.url` 为 http URL，已改 `path.resolve(process.cwd(), ...)`；Rust 侧 `include_str!("../../../tests/fixtures/smart-route-parity.json")` 编译通过。
- `crates/pony-protocol` 与 `crates/pony-provider` 的 clippy 棘轮与全量 check 由 Lead 收口时统一跑。

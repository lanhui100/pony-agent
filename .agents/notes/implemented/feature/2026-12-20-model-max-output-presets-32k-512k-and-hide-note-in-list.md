# Agent Note: 模型最大输出快选档位改为 32K–512K，并移除模型列表中的简短备注

Status: implemented

## Problem

`e` 打开的模型能力编辑器（TUI `crates/pony-tui/src/tui/model_window_editor.rs`）与桌面端 `ProviderConfigPage.vue` 的最大输出「常用规格」快选档位长期停留在 `4K / 8K / 16K / 32K / 64K / 128K`（`crates/pony-provider/src/model_window.rs` 的 `MAX_OUTPUT_TOKEN_PRESETS` 与 `useProviderConfigEditor.ts` 的 `MAX_OUTPUT_TOKEN_PRESETS`），与当前主流模型 32K–512K 的输出天花板的实际使用习惯脱节：低档位（4K/8K/16K）几乎不会被选中，而 256K/512K 只能手输。

同时，模型列表中把用户填写的「简短备注」（`note`，≤60 字，设计用途是注入智选上下文供主模型参考）直接拼在模型名后面展示（TUI `panels::model_list_row` 用 ` — {note}` 后缀，桌面端模型行用 ` · {note}` 后缀），在模型较多时挤占宽度、干扰模型名辨识；而备注本身仍可在编辑表单中查看与修改。

## Decision

1. **最大输出快选档位收敛并上调为 `32K / 64K / 128K / 256K / 512K`**：
   - `crates/pony-provider/src/model_window.rs` 的 `MAX_OUTPUT_TOKEN_PRESETS` 改为 `&[32_000, 64_000, 128_000, 256_000, 512_000]`（单一真源，TUI 编辑器与「常用规格」行自动跟随，`←/→` 在档位间循环并回绕）；
   - 桌面端 `src/components/provider-config/useProviderConfigEditor.ts` 的 `MAX_OUTPUT_TOKEN_PRESETS` 同步改为 `[32000, 64000, 128000, 256000, 512000]`；
   - 手输仍接受任意正整数（上限 `MAX_OUTPUT_TOKENS_LIMIT = 1_000_000` 不变），旧的小值配置不回写、不迁移。
2. **模型列表不再展示简短备注**：
   - TUI `crates/pony-tui/src/tui/render/panels.rs` 的 `model_list_row` 删除 `item.note` 后缀拼接；
   - 桌面端 `src/components/ProviderConfigPage.vue` 模型列表行删除 `<template v-if="model.note"> · {{ model.note }}</template>`；
   - 备注字段本身、持久化格式（`providers.json` 的 `note`）与编辑表单回显保持不变，智选上下文注入不受影响。

## Alternatives considered

1. **方案 A：只改 TUI 的 `MAX_OUTPUT_TOKEN_PRESETS`，桌面端保持旧档位**
   - 优点：改动面最小。
   - 缺点：常量注释明确要求与桌面端 `MAX_OUTPUT_TOKEN_PRESETS` 对齐；两端口径分叉会导致用户在不同端看到的「常用规格」不一致，后续维护需双份记忆。
2. **方案 B：保留 4K/8K/16K 并在末尾追加 256K/512K**
   - 优点：无任何档位被移除。
   - 缺点：7 个档位在编辑面板一行内过密（尤其 TUI 宽度有限），且与用户「从 32K 开始、到 512K」的明确诉求不符；小输出需求仍可手输。
3. **方案 C：从模型列表与编辑表单中彻底删除备注字段（含盘上 `note` 键）**
   - 优点：列表更干净，减少一处信息噪音。
   - 缺点：备注是智选（Smart Route）上下文注入的输入真值，删除字段会破坏已记录的能力与既有 ADR（`2026-12-15-smart-route-model-tier-and-note.md`）；本次只要求列表不显示，保留字段与编辑入口即可。

## Verification

- `bash scripts/cargo-lane.sh test -p pony-provider --lib model_window`：18 passed，含 `MAX_OUTPUT_TOKEN_PRESETS` 精确值断言与十进制往返解析。
- `bash scripts/cargo-lane.sh test -p pony-tui --lib model_window_editor` 与 `bash scripts/cargo-lane.sh test -p pony-tui --lib`：533 passed，含最大输出档位渲染（32K–512K 且不含 4K/8K/16K）、`→` 循环 128K→256K→512K→32K→64K→128K、保存备注后模型列表不含备注文本。
- `npx vitest run tests/ProviderConfigPage.spec.ts`：26 passed，含桌面端 `output-preset-32K..512K` 存在且 `16K` 不存在、模型行不展示备注。
- `npx vue-tsc --noEmit`：exit 0。
- `bash scripts/cargo-lane.sh clippy -p pony-provider -p pony-tui --lib --tests`：exit 0。

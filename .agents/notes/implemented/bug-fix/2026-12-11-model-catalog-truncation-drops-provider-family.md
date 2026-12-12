# Agent Note: 模型目录截断按家族轮转取样，且请求模型未命中时留痕

Status: implemented

## Problem

`parse_model_catalog_body`（`crates/pony-provider/src/provider/model_catalog.rs`）对上游
`/v1/models` 的结果先 `sort()` 再 `truncate(MODEL_CATALOG_LIMIT=1000)`。这是**按字典序切尾**：
排在字母表末尾的 provider 家族会被整族丢弃，且没有任何「哪些家族被丢」的信号。

2026-12-11 现场实证（TUI 会话 `pa_01a2654f-76c8-7cd3-b9d9-f689c53a67e8`）：网关
`tokens.ponyjob.top` 返回 1087 条，`workbuddy/*` 6 条排在第 1071 名之后，全部落在截断线外
（日志 `model-catalog truncated: 1087 -> 1000 entries`）。本地 `providers.json` 随之失去
`workbuddy/deepseek-v4.1-flash`，而 `model-preferences.json` 的默认模型仍是它。

`ProviderRegistryStore::resolve_selection`（`crates/pony-provider/src/config.rs`）在
`model_id` 查不到时静默走 `.or_else(selected_model_id)`，于是请求被替换成
`deepseek/deepseek-v4.1-flash`——同名、但属另一家上游。该上游 key 欠费返回 402，触发了
跨 provider 故障转移；换手候选 `magpie` 的命名空间是 `trae-cn/...`，收到
`deepseek/deepseek-v4.1-flash` 后返回 404 `magpie knows no model`。终态错误只剩最后一条
404，真实的 402 根因被换手层覆盖，用户侧表现为「发一句你好就失败，且没有具体原因」。

## Decision

1. `model_catalog.rs`：超上限时改走 `truncate_by_family_fair_share`——按 `<prefix>/...` 的
   前缀分桶（无前缀的 id 自成一族），家族内按字典序、家族间轮转取样，取满上限后把结果
   重新排序还原字典序。任何家族的靠前条目都不会因为排在字母表末尾而整族消失。
2. `config.rs::resolve_selection`：`model_id` 明确传入但一条都没命中时，保持既有回落行为
   （没有模型就发不出请求），但补一条结构化 warn `model_request_fallback`
   （`provider_name` / `requested_model` / `registered_model_count`），让「header 显示 A、
   实际发 B」这种口径分叉在日志里可诊断。
3. 回归测试：`truncation_keeps_every_family_instead_of_dropping_the_alphabet_tail`
   （30 家族 × 40 条 = 1200 条超上限，断言字母表末尾家族仍被保住、每族至少一条、输出仍是
   字典序）。

## Alternatives considered

- **提高 `MODEL_CATALOG_LIMIT`**（如 2000）：只是把截断线往后推，网关再长一次就复发，
  且没有解决「整族消失」的形态问题。否决。
- **不截断，全量落盘**：1087 条已经让 `providers.json` 涨到 825KB；网关目录无上限约束，
  TUI 面板与注册表读写都会被拖着走。否决。
- **让目录发现只增量合并、永不删除本地条目**（`apply_models_discovered` 保留缺席条目）：
  能挡住本次症状，但会永久留住上游已下架的死条目，需要另建一套「下线可见性」语义。
  实测该改动会让 `tui_acceptance::test_models_discovery_persists_ids_to_provider`
  的「写入 2 条」契约变成 3 条（注册表归一化会补一条默认模型），属于独立议题，本次不动。
- **在 `resolve_selection` 里硬失败（找不到模型就报错）**：会把「注册表暂时为空/首次启动」
  这类合法路径一起打死，改变既有公共行为。否决；只加留痕。

## Consequences

- 截断后每个家族都能保住最靠前的条目，`workbuddy/*` 不再是「排在 z 就消失」。
- 截断仍会丢弃各家族的尾部条目（本次 1087 条只保 1000 条），这是上限本身的代价；被丢的
  是每族尾部的靠后条目，而不是整族。
- `model_request_fallback` 让「偏好模型已不存在 → 静默换模型」在生产日志里可查；错误文案
  仍是原有的换手终态文案，未改动。

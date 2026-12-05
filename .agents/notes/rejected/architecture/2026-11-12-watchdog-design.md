# Agent Note: 技能根 Watchdog 热刷新机制设计（B074）

Status: rejected — 既有「每轮重扫 + `build_session_delta_notice`」已覆盖会话内技能变更；引入常驻文件监听依赖与后台线程的收益不足以承担跨平台维护成本

## Proposal

背景：原提案（`backlog:B074`）拟引入轻量级文件监听（如 `notify` crate）监听技能根目录，增加 200ms 去抖稳定窗口，经 `delta_notice` 通道触发局部刷新以替代每轮重扫。

落地核查发现：全仓无 `notify` 依赖与 200ms 监听实现，唯一关联测试 `wave2_b074_watchdog.rs` 仅为 `assert!(true);` 占位断言。实测既有「每轮重扫 + `build_session_delta_notice`」在当前技能目录规模下延迟极低、无跨平台文件句柄/inotify 泄漏风险且保持 KV-cache semistable 段不变。经 `B1795831359205` 人工裁决，正式否决本提案并删除占位测试文件。

## Alternatives considered

- **按原提案引入 `notify` 常驻监听线程与 200ms 去抖**：增加新第三方依赖、跨平台（macOS FSEvents / Linux inotify / Windows ReadDirectoryChanges）边界维护与线程生命周期清理复杂度，当前规模下收益极低，故落选。
- **继续保留在 `proposed/` 与 `assert!(true)` 占位测试**：导致提案树长期滞留与测试账本失真，故落选。

## 复活条件

仅当真实工作区技能数量增长导致每轮重扫 I/O 成为可观测热路径瓶颈（例如单轮扫描 P95 > 50ms）时，再结合平台统一的轻量级监听抽象重新立项。

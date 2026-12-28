//! 红相测试：tools/hooks 审核缺陷修复（C6–C12，Test Agent 独立写域）。
//!
//! 契约来源：`.dev-team/contract-matrix-tools-hooks-fix.md`（W1-B）。
//! 本文件只测黑盒行为，不修改任何业务代码。
//!
//! 进程级隔离说明：hook 审计缓冲（`HOOK_AUDIT_BUFFER`）与 `PONY_WORKSPACE_ROOT` 环境变量
//! 都是进程全局状态，因此本文件内所有用例统一通过 [`HOOK_ENV_LOCK`] 串行执行，避免并行
//! 用例互相污染。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pony_protocol::hooks::{
    AgentHookDescriptor, AgentHookExecutor, HookClass, HookFailurePolicy, HookRecoveryMode,
    HookReplayRequirements, HookResultKind, HookSideEffectPersistenceRequirements,
    HookTraceRequirements, TurnHookPoint,
};
use pony_tools::hook_commands::{
    build_hooks_from_json_str, clear_hook_audit_events, hook_audit_events, CommandHookExecutor,
    CommandHookSpec, HookSpec, DEFAULT_HOOK_TIMEOUT_MS,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// 进程级测试隔离与夹具
// ---------------------------------------------------------------------------

static HOOK_ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_hook_env() -> std::sync::MutexGuard<'static, ()> {
    HOOK_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pony-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

fn guard_descriptor(name: &str, point: TurnHookPoint) -> AgentHookDescriptor {
    AgentHookDescriptor {
        contract_version: "v1".to_string(),
        name: name.to_string(),
        class: HookClass::Guard,
        priority: 0,
        timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        allowed_hook_points: vec![point],
        allowed_result_kinds: vec![HookResultKind::Allow, HookResultKind::Deny],
        can_block: true,
        default_failure_policy: HookFailurePolicy::FailTurn,
        allowed_failure_policies: vec![HookFailurePolicy::FailTurn],
        default_recovery_mode: HookRecoveryMode::ReplayRequired,
        trace_requirements: HookTraceRequirements {
            include_name: true,
            include_hook_point: true,
            include_elapsed_ms: true,
            include_result_summary: true,
        },
        replay_requirements: HookReplayRequirements {
            include_hook_order: true,
            include_input_summary: true,
        },
        side_effect_persistence_requirements: HookSideEffectPersistenceRequirements {
            require_persistence_evidence: false,
            require_effect_summary: false,
        },
    }
}

fn contains_truncation_marker(text: &str) -> bool {
    text.to_ascii_lowercase().contains("truncat") || text.contains("截断")
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// ---------------------------------------------------------------------------
// C6：正常退出但孙进程持有管道 → 必须在 timeoutMs + 有界 drain 内返回
// ---------------------------------------------------------------------------

#[test]
fn c6_hook_returns_within_timeout_plus_bounded_drain_when_grandchild_holds_pipes() {
    let _lock = lock_hook_env();
    // 命令本身立刻退出（shell 不等待后台作业），但后台 `sleep` 继承了 stdout/stderr 管道写端。
    // 当前实现走“正常退出”分支后无界 join 读线程，会被 sleep 拖到 6s；
    // 修复后必须按 timeoutMs(500ms) + 有界 drain(≤2s) 返回，绝不永久阻塞。
    let config = r#"{"hooks":{"c6-hang":{"command":"sleep 6 &","timeoutMs":500}}}"#;
    let (registry, executor) = build_hooks_from_json_str(config).expect("parse hook config");
    let descriptors = registry.list();
    let descriptor = descriptors
        .iter()
        .find(|d| d.name == "c6-hang")
        .expect("c6-hang descriptor registered");

    let started = Instant::now();
    let result = executor.execute(descriptor, TurnHookPoint::ToolCallStart);
    let elapsed = started.elapsed();

    // 返回 Ok 或 Err 均可（空 stdout 不是合法 JSON，通常为 Err），唯一硬约束是不挂死。
    assert!(
        result.is_err() || result.is_ok(),
        "hook execution must return a result"
    );
    assert!(
        elapsed < Duration::from_millis(2_500),
        "孙进程持有管道时 hook 必须在 timeoutMs(500ms)+有界 drain(≤2s) 内返回，实际耗时 {:?}（result={:?}）",
        elapsed,
        result.is_err()
    );
}

// ---------------------------------------------------------------------------
// C7：输出超上限（stdout 256KiB / stderr 64KiB）→ 截断并标记 truncated
// ---------------------------------------------------------------------------

#[test]
fn c7_hook_output_is_truncated_and_marked_truncated() {
    let _lock = lock_hook_env();
    let hook_name = format!("c7-truncate-{}", uuid::Uuid::new_v4());

    // 1) stderr 超 64KiB：stdout 仍是合法 JSON，结果必须成功且携带截断证据。
    let stderr_flood = r#"printf '{"decision":"allow","summary":"ok"}'; head -c 200000 /dev/zero >&2"#;
    let mut specs = BTreeMap::new();
    specs.insert(
        hook_name.clone(),
        CommandHookSpec::new(stderr_flood),
    );
    let executor = CommandHookExecutor::new(specs);
    let descriptor = guard_descriptor(&hook_name, TurnHookPoint::ToolCallStart);
    let result = executor
        .execute(&descriptor, TurnHookPoint::ToolCallStart)
        .expect("stderr 洪泛时 stdout 仍是合法 JSON，结果应成功");
    let evidence = format!(
        "{} {}",
        result.trace_summary,
        result.input_summary.clone().unwrap_or_default()
    );
    assert!(
        contains_truncation_marker(&evidence),
        "stderr 超过 64KiB 上限时必须截断并在 trace/summary 标注 truncated，实际 trace_summary={:?} input_summary={:?}",
        result.trace_summary,
        result.input_summary
    );

    // 2) stdout 超 256KiB：要么截断后解析失败并带截断证据，要么成功但 trace 长度受限且带证据。
    let stdout_flood = r#"printf '{"decision":"allow","summary":"'; head -c 300000 /dev/zero | tr '\0' 'x'; printf '"}'"#;
    let mut specs = BTreeMap::new();
    specs.insert(hook_name.clone(), CommandHookSpec::new(stdout_flood));
    let executor = CommandHookExecutor::new(specs);
    let stdout_result = executor.execute(&descriptor, TurnHookPoint::ToolCallStart);
    match stdout_result {
        Err(message) => assert!(
            contains_truncation_marker(&message),
            "stdout 超 256KiB 被拒绝时必须说明截断，实际错误：{message}"
        ),
        Ok(result) => {
            assert!(
                result.trace_summary.len() <= 256 * 1024,
                "stdout 超过 256KiB 上限时必须截断，trace_summary 长度仍为 {} 字节",
                result.trace_summary.len()
            );
            let evidence = format!(
                "{} {}",
                result.trace_summary,
                result.input_summary.clone().unwrap_or_default()
            );
            assert!(
                contains_truncation_marker(&evidence),
                "stdout 超过 256KiB 上限时必须标注 truncated，实际 trace_summary 前缀={:?}",
                result
                    .trace_summary
                    .chars()
                    .take(120)
                    .collect::<String>()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// C8：timeoutMs 超过 5000 时按 5000 生效
// ---------------------------------------------------------------------------

#[test]
fn c8_timeout_ms_above_5000_is_clamped_to_5s() {
    let _lock = lock_hook_env();
    let config =
        r#"{"hooks":{"c8-clamp":{"command":"sleep 7; printf '{\"decision\":\"allow\"}'","timeoutMs":60000}}}"#;
    let (registry, executor) = build_hooks_from_json_str(config).expect("parse hook config");
    let descriptor = registry
        .list()
        .iter()
        .find(|d| d.name == "c8-clamp")
        .expect("c8-clamp descriptor");

    let started = Instant::now();
    let result = executor.execute(descriptor, TurnHookPoint::ToolCallStart);
    let elapsed = started.elapsed();

    assert!(
        result.is_err(),
        "timeoutMs=60000 必须按 5000 上限生效（sleep 7 应在约 5s 超时被杀），实际 {:?}（耗时 {:?}）",
        result,
        elapsed
    );
    assert!(
        elapsed >= Duration::from_millis(3_500),
        "超时必须真实发生而非立即失败，实际耗时 {:?}: {:?}",
        elapsed,
        result
    );
    assert!(
        elapsed < Duration::from_millis(6_500),
        "timeoutMs=60000 应按 5000 生效，实际等待 {:?}（若按 60s 上限则不会在 6.5s 内返回）",
        elapsed
    );
}

// ---------------------------------------------------------------------------
// C9：配置可声明 class（缺省 guard）；observe 类 hook 允许 observe 决策
// ---------------------------------------------------------------------------

#[test]
fn c9_config_class_observe_accepts_observe_decision_and_defaults_to_guard() {
    let _lock = lock_hook_env();
    let config = r#"{
        "hooks": {
            "c9-observe": {"command": "printf '{\"decision\":\"observe\",\"summary\":\"seen\"}'", "class": "observe"},
            "c9-default": {"command": "printf '{\"decision\":\"allow\"}'"}
        }
    }"#;
    let (registry, executor) = build_hooks_from_json_str(config).expect("parse hook config");

    let observe_desc = registry
        .list()
        .iter()
        .find(|d| d.name == "c9-observe")
        .expect("c9-observe descriptor")
        .clone();
    assert_eq!(
        observe_desc.class,
        HookClass::Observe,
        "配置声明的 class:\"observe\" 必须进入注册描述符"
    );

    let default_desc = registry
        .list()
        .iter()
        .find(|d| d.name == "c9-default")
        .expect("c9-default descriptor");
    assert_eq!(
        default_desc.class,
        HookClass::Guard,
        "未声明 class 的 hook 缺省必须是 guard"
    );

    let result = executor
        .execute(&observe_desc, TurnHookPoint::ToolCallStart)
        .expect("class:\"observe\" 的 hook 返回 decision=observe 必须成功，不得报错");
    assert_eq!(
        result.result_kind,
        HookResultKind::Observe,
        "observe 类 hook 的 result_kind 必须是 Observe"
    );
    assert_eq!(result.hook_class, HookClass::Observe);
    assert!(!result.blocked);
}

// ---------------------------------------------------------------------------
// C10：hook cwd 基准为注入的 workspace root（而非进程 cwd）
// ---------------------------------------------------------------------------

#[test]
fn c10_hook_cwd_base_is_injected_workspace_root_not_process_cwd() {
    let _lock = lock_hook_env();
    let root_a = TempDirGuard::new("c10-root-a");
    let root_b = TempDirGuard::new("c10-root-b");
    std::fs::create_dir_all(root_a.path().join("sub")).expect("create sub a");
    std::fs::create_dir_all(root_b.path().join("sub")).expect("create sub b");

    let script = r#"pwd > marker.txt; printf '{"decision":"allow"}'"#;
    let hook_name = format!("c10-probe-{}", uuid::Uuid::new_v4());
    let descriptor = guard_descriptor(&hook_name, TurnHookPoint::ToolCallStart);

    // 当前唯一可用的注入缝是 PONY_WORKSPACE_ROOT：显式相对 cwd 必须相对注入根解析。
    let env_a = EnvGuard::set("PONY_WORKSPACE_ROOT", root_a.path());
    let specs = BTreeMap::from([(
        hook_name.clone(),
        HookSpec::shell(script).with_cwd("sub"),
    )]);
    let executor = CommandHookExecutor::from_specs(specs);
    executor
        .execute(&descriptor, TurnHookPoint::ToolCallStart)
        .expect("hook should run under injected workspace root");
    let marker_a = std::fs::read_to_string(root_a.path().join("sub").join("marker.txt"))
        .expect("相对 cwd \"sub\" 必须解析到注入 root 内的 sub 目录");
    assert_eq!(
        canonical(Path::new(marker_a.trim())),
        canonical(&root_a.path().join("sub")),
        "hook 工作目录必须是注入 root 下的 sub，而不是进程 cwd"
    );

    // 最接近断言（红相）：合约要求“注入的 workspace root，非进程 cwd / 不再依赖环境变量”，
    // 但当前 API 形态尚无构造期注入入口（如 with_workspace_root），每次 execute 都回读进程环境。
    // 该断言固定“注入应在构造期绑定”的语义：执行前改变进程环境变量，不得让已构造的 executor
    // 改变工作区基准。
    drop(env_a);
    let _ = std::fs::remove_file(root_a.path().join("sub").join("marker.txt"));
    let _ = std::fs::remove_file(root_b.path().join("sub").join("marker.txt"));
    let _env_b = EnvGuard::set("PONY_WORKSPACE_ROOT", root_b.path());
    executor
        .execute(&descriptor, TurnHookPoint::ToolCallStart)
        .expect("hook should still run");
    assert!(
        root_a.path().join("sub").join("marker.txt").exists(),
        "workspace root 必须在 executor 构造期注入绑定；当前实现每次执行回读 PONY_WORKSPACE_ROOT，\
         环境切到 root_b 后 cwd 漂移（root_a/sub 下无新 marker）"
    );
    assert!(
        !root_b.path().join("sub").join("marker.txt").exists(),
        "已构造的 executor 不得因进程环境变量变化把 cwd 漂到 root_b"
    );
}

// ---------------------------------------------------------------------------
// C11：审计缓冲容量上限 256 与 FIFO 语义（保留性契约）
// ---------------------------------------------------------------------------

#[test]
fn c11_hook_audit_buffer_caps_at_256_with_fifo_eviction() {
    let _lock = lock_hook_env();
    clear_hook_audit_events();

    // 用越界 cwd 触发 `hook_cwd_denied` 审计事件（不 spawn 子进程，快速且确定）。
    // 每个 hook 名唯一，便于验证 FIFO 淘汰顺序。
    let total = 300usize;
    let mut specs = BTreeMap::new();
    for index in 0..total {
        let name = format!("c11-cap-{index:03}");
        specs.insert(
            name,
            HookSpec::argv(vec!["/bin/echo".to_string(), "{}".to_string()])
                .with_cwd("../../../../../../.."),
        );
    }
    let executor = CommandHookExecutor::from_specs(specs);

    for index in 0..total {
        let name = format!("c11-cap-{index:03}");
        let descriptor = guard_descriptor(&name, TurnHookPoint::ToolCallStart);
        let result = executor.execute(&descriptor, TurnHookPoint::ToolCallStart);
        assert!(
            result.is_err(),
            "越界 cwd 必须失败闭合（同时记录审计事件），index={index}"
        );
    }

    let events = hook_audit_events();
    assert_eq!(
        events.len(),
        256,
        "审计缓冲容量上限必须为 256，实际 {}",
        events.len()
    );
    assert!(
        events.iter().all(|event| event.event == "hook_cwd_denied"),
        "本用例只应产生 hook_cwd_denied 事件"
    );
    assert_eq!(
        events.first().map(|event| event.hook_name.as_str()),
        Some("c11-cap-044"),
        "FIFO 淘汰后最旧保留事件应为第 45 条（index=44）"
    );
    assert_eq!(
        events.last().map(|event| event.hook_name.as_str()),
        Some("c11-cap-299"),
        "最新事件应为 index=299"
    );
}

// ---------------------------------------------------------------------------
// C12：schema 与实现一致（class 字段 / timeoutMs 上限 / hookPoint 枚举）
// ---------------------------------------------------------------------------

#[test]
fn c12_hooks_schema_matches_implementation_contract() {
    let schema_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/contracts/hooks.v1.schema.json");
    let raw = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", schema_path.display()));
    let schema: Value = serde_json::from_str(&raw).expect("hooks.v1.schema.json 必须是合法 JSON");

    let hook_spec_props = schema
        .get("definitions")
        .and_then(|defs| defs.get("hookSpec"))
        .and_then(|spec| spec.get("properties"))
        .expect("schema 缺少 definitions.hookSpec.properties");

    // 1) class 字段（C9 配置面依赖）及枚举值。
    let class_prop = hook_spec_props.get("class").unwrap_or_else(|| {
        panic!("schema hookSpec 缺少 `class` 字段（配置可声明 class、缺省 guard 的契约依赖它）")
    });
    let class_enum: BTreeSet<&str> = class_prop
        .get("enum")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("hookSpec.class 必须声明 enum，实际：{class_prop}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        class_enum.contains("guard"),
        "hookSpec.class enum 必须包含 guard，实际 {class_enum:?}"
    );
    assert!(
        class_enum.contains("observe"),
        "hookSpec.class enum 必须包含 observe，实际 {class_enum:?}"
    );

    // 2) timeoutMs 上限与实现常量一致。
    let timeout_prop = hook_spec_props
        .get("timeoutMs")
        .expect("schema hookSpec 缺少 timeoutMs");
    assert_eq!(
        timeout_prop.get("maximum").and_then(Value::as_u64),
        Some(DEFAULT_HOOK_TIMEOUT_MS),
        "schema timeoutMs.maximum 必须等于 DEFAULT_HOOK_TIMEOUT_MS"
    );
    assert_eq!(DEFAULT_HOOK_TIMEOUT_MS, 5_000);

    // 3) hookPoint 枚举与 TurnHookPoint 的 snake_case 序列化名集合完全一致。
    let schema_points: BTreeSet<String> = schema
        .get("definitions")
        .and_then(|defs| defs.get("hookPoint"))
        .and_then(|point| point.get("enum"))
        .and_then(Value::as_array)
        .expect("schema 缺少 definitions.hookPoint.enum")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let all_points = [
        TurnHookPoint::TurnPrepareStart,
        TurnHookPoint::TurnPrepareEnd,
        TurnHookPoint::ContextBuildStart,
        TurnHookPoint::ContextBuildEnd,
        TurnHookPoint::ModelCallStart,
        TurnHookPoint::ModelResponseEnd,
        TurnHookPoint::ToolCallStart,
        TurnHookPoint::ToolCallEnd,
        TurnHookPoint::CheckpointPersistStart,
        TurnHookPoint::CheckpointPersistEnd,
        TurnHookPoint::TurnFinalizeStart,
        TurnHookPoint::TurnFinalizeEnd,
        TurnHookPoint::PlannerTurnPreflight,
        TurnHookPoint::PlannerToolSelection,
        TurnHookPoint::PlannerGraphDecision,
        TurnHookPoint::CapabilityResolve,
        TurnHookPoint::SkillToolActionsResolve,
        TurnHookPoint::CapabilitySourceIngress,
        TurnHookPoint::SkillSourceIngress,
    ];
    let impl_points: BTreeSet<String> = all_points
        .iter()
        .map(|point| {
            serde_json::to_value(point)
                .expect("serialize TurnHookPoint")
                .as_str()
                .expect("TurnHookPoint serializes to string")
                .to_string()
        })
        .collect();
    assert_eq!(
        schema_points, impl_points,
        "schema hookPoint 枚举必须与 TurnHookPoint snake_case 序列化名一致"
    );
}

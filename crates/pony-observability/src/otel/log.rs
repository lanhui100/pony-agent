//! 最小 JSON 日志面（Wave43 D8）。
//!
//! 契约：只服务本次新增的 trace 相关代码路径，**不替换**存量 `eprintln!`
//! （PA-119 债务豁免范围不得借本次扩大）。
//!
//! Wave-4 C4 增量：
//! - `trace_id` 在存在活跃 turn 时必须写入真实的 32 位十六进制 trace_id（无活跃 turn 才写 `null`）；
//! - 桌面端可经 `set_log_file_path` 注入落盘路径（追加 + 512KiB 轮转上限），
//!   落盘异常一律降级为「不落盘」，绝不阻塞、绝不 panic；
//! - 输出/落盘前统一过 [`crate::ponysentry::sanitize`] 脱敏。
//!
//! Wave-4.1 修复（L3-A #3/#4）：
//! - 文件 sink 全程持有**同一把进程级 Mutex**（取路径 → 判长度 → 轮转 → 写整行），
//!   且行尾并入**同一次** `write_all`，并发行不会交错成非法 JSON；
//! - 轮转失败时**保留原文件并放弃本轮落盘**，绝不 truncate 销毁既有日志。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// 日志单文件体积上限（字节）= 512KiB（Wave-4 C4.2；与 NFR `observability.log_file_max_bytes` 对齐）。
const LOG_FILE_MAX_BYTES: u64 = 524_288;

/// 文件 sink 的全局状态：路径 + 串行化锁（`None` ⇒ 仅输出 stdout）。
static LOG_FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn log_file_slot() -> MutexGuard<'static, Option<PathBuf>> {
    LOG_FILE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 注入桌面端日志落盘路径（追加写；父目录不存在则按需创建，启动自检日志）。
///
/// 调用方：Tauri 启动装配点（`app.path().app_data_dir()` 解析后注入
/// `<app_data_dir>/logs/pony-agent.log`）及 CLI 启动路径。
/// 语义：幂等，重复注入以最后一次为准；创建父目录失败降级为 stderr 警告并放弃文件写入，
/// 不返回错误、不 panic（日志不可用绝不阻断主链路）。
pub fn set_log_file_path(path: impl Into<PathBuf>) {
    let path = path.into();
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("[pony-agent] WARN: 无法创建日志父目录 `{}`: {err}", parent.display());
            return;
        }
    }
    *log_file_slot() = Some(path.clone());

    // 启动自检：尝试打开/创建日志文件。失败则 warn 到 stderr 并继续。
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(file) => {
            drop(file);
        }
        Err(err) => {
            eprintln!("[pony-agent] WARN: 日志文件 `{}` 创建/打开自检失败: {err}", path.display());
        }
    }
}

/// 读取当前注入的日志落盘路径（诊断/测试用）。
pub fn log_file_path() -> Option<PathBuf> {
    log_file_slot().clone()
}

/// CLI/TUI 形态的运行日志落盘路径（与桌面端 `<app_data_dir>/logs/pony-agent.log` 同口径）。
///
/// 取舍：**统一**落到 `logs/pony-agent.log`，不复用 TUI 既有的 `~/.pony-agent/tui-logs/`——
/// 后者是会话调试产物（整屏 dump），把结构化 JSON 运行日志混进去会让取证面变脏。
/// 优先级：`dirs::state_dir()`（Linux = `$XDG_STATE_HOME` 或 `~/.local/state`）>
/// `$HOME/.local/state`；都不可得时返回 `None`（仅 stdout，不阻塞启动）。
///
/// 曾经 `crates/pony-tui/src/tui.rs` 与 `crates/pony-cli/src/main.rs` 各有一份逐字相同的
/// 副本（2026-11-28 收敛到本处）：两处同时演化时 CLI 与 TUI 会把日志写进不同目录，
/// 而这类漂移没有任何测试会红。
pub fn bin_log_file_path() -> Option<PathBuf> {
    let base = dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".local").join("state")))?;
    Some(base.join("pony-agent").join("logs").join("pony-agent.log"))
}

/// 输出一行 JSON 日志。
///
/// 调用方：trace 装配与导出失败降级路径（例如导出错误时 `warn` 一条）。
/// 语义：单行 JSON，至少含 `level` / `message` / `ts` / `trace_id` 四个字段；
/// 输出目标为进程 **stdout**（供宿主/运维按行采集）并在注入了落盘路径时同步追加到日志文件；
/// 不做异步排队、不依赖日志框架。
/// `level` 取字面量 `"debug"` / `"info"` / `"warn"` / `"error"`——**调用点必须直接写
/// 字面量**（本模块不提供 level 常量，以免静态扫描断言失效）。
/// `trace_id` 参数为 `None` 时**先**取当前活跃 turn 的真实 trace_id（Wave-4 C4.1），
/// 仍取不到才输出 JSON `null`，不得省略键。
/// 失败语义：本函数不返回错误、不 panic；写 stdout/文件失败时静默丢弃。
pub fn log_json(level: &str, message: &str, trace_id: Option<&str>) {
    write_json_line(level, message, trace_id, &[]);
}

/// 核心字段名集合：extras 不得覆盖这些键（保持日志协议稳定）。
const RESERVED_LOG_KEYS: [&str; 4] = ["level", "message", "ts", "trace_id"];

/// 携带**结构化字段（extras）**的 JSON 日志（Wave-6 K6）。
///
/// 语义：
/// - 与 [`log_json`] 完全同一格式，仅把 `extras` **平铺**到同一行 JSON 的**根级**；
/// - extras 中的键若与核心键（`level`/`message`/`ts`/`trace_id`）冲突则**忽略**（不覆盖）；
/// - 数值型 extra 保持 JSON number（严禁序列化成字符串）——供日志收集器直接做指标化；
/// - `sink` 为可注入输出（测试/自定义采集用）：写入单行 JSON（含换行）；
///   生产调用点应使用 `write_json_line` 或本函数配合 `&mut Vec<u8>` 之外的缺省 sink。
///
/// 向后兼容：未提供 extras 时输出与 [`log_json`] 100% 一致（同一实现路径）。
pub fn log_json_with_extras(
    level: &str,
    message: &str,
    trace_id: Option<&str>,
    extras: &[(&str, serde_json::Value)],
    sink: &mut Vec<u8>,
) {
    let line = build_json_line(level, message, trace_id, extras);
    sink.extend_from_slice(line.as_bytes());
    sink.push(b'\n');
    emit_stdout_and_file(&line);
}

/// 构造单行 JSON（不写出）：供 [`log_json`] / [`log_json_with_extras`] 共用，保证格式同源。
fn build_json_line(
    level: &str,
    message: &str,
    trace_id: Option<&str>,
    extras: &[(&str, serde_json::Value)],
) -> String {
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    // C4.3：落盘与输出前统一脱敏（调用方可能传入未经清洗的外部内容）。
    let sanitized = crate::ponysentry::sanitize(message);
    // C4.1：显式未提供时回落到当前活跃 turn 的真实 trace_id；取不到才为 null。
    let resolved_trace_id = trace_id
        .map(str::to_string)
        .or_else(crate::otel::current_trace_id);
    let mut record = serde_json::Map::new();
    record.insert("level".to_string(), serde_json::json!(level));
    record.insert("message".to_string(), serde_json::json!(sanitized));
    record.insert("ts".to_string(), serde_json::json!(timestamp));
    // Option 序列化为 null 时键仍然存在（契约：不得省略 trace_id 键）。
    record.insert("trace_id".to_string(), serde_json::json!(resolved_trace_id));
    for (key, value) in extras {
        if RESERVED_LOG_KEYS.contains(key) {
            continue; // 核心键不可被 extras 覆盖
        }
        // B240：extras 与 `message` **同一条脱敏流水线**。此前只脱敏 message，
        // `params` / `error` 等结构化字段明文进 stdout/日志文件（含 home 路径、Bearer、
        // 裸 token、`apiKey` 形态）——与 C4.3 的「输出/落盘前统一脱敏」契约直接冲突。
        // 只脱敏字符串、数字/布尔保持原类型（词表外值不得被改成字符串而破坏指标化）。
        record.insert(
            (*key).to_string(),
            crate::ponysentry::sanitize_json(value),
        );
    }
    serde_json::Value::Object(record).to_string()
}

/// 进程级输出目标开关：默认 `false`（stdout）⇒ 既有调用方行为逐字节不变。
static LOG_TO_STDERR: AtomicBool = AtomicBool::new(false);

const CONSOLE_ENABLED: u8 = 0;
const CONSOLE_SUPPRESSED: u8 = 1;
const CONSOLE_SUPPRESSED_STRICT: u8 = 2;

/// 进程级控制台输出模式：默认 `CONSOLE_ENABLED` ⇒ 既有调用方行为逐字节不变；
/// `CONSOLE_SUPPRESSED` 仅写落盘文件 sink（若文件 sink 未就绪则降级到 stderr，避免诊断丢失）；
/// `CONSOLE_SUPPRESSED_STRICT` 严格静默（即使无文件 sink 也不回退到控制台，供 `--no-persist` + `--quiet`/`--output-format json` 使用）。
static CONSOLE_MODE: AtomicU8 = AtomicU8::new(CONSOLE_ENABLED);

/// JSON 日志控制台输出模式（语义枚举，避免裸 bool 参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleOutput {
    Enabled,
    Suppressed,
    SuppressedStrict,
}

/// 把 JSON 日志行的缺省输出目标从 stdout 改道 stderr（幂等）。调用方：无头 CLI 在
/// `--output-format jsonl|sse` 下必须让 stdout 只承载结构化事件（wave-59 契约 C1）；
/// TUI 在 stderr 已成功重定向到运行日志后调用，避免内部 JSON 覆盖全屏消息区；
/// 落盘 sink 不受影响，默认值仍为 stdout。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn set_stderr_output(enabled: bool) {
    LOG_TO_STDERR.store(enabled, Ordering::SeqCst);
}

/// 控制 JSON 日志是否输出到控制台（stdout/stderr）；不影响文件落盘 sink。
pub fn set_console_output(mode: ConsoleOutput) {
    let encoded = match mode {
        ConsoleOutput::Enabled => CONSOLE_ENABLED,
        ConsoleOutput::Suppressed => CONSOLE_SUPPRESSED,
        ConsoleOutput::SuppressedStrict => CONSOLE_SUPPRESSED_STRICT,
    };
    CONSOLE_MODE.store(encoded, Ordering::SeqCst);
}

/// 查询控制台诊断输出是否开启（默认 `true`；CLI `text` 模式未传 `-v` 时为 `false`）。
pub fn is_console_output_enabled() -> bool {
    CONSOLE_MODE.load(Ordering::SeqCst) == CONSOLE_ENABLED
}

/// 输出底层诊断行：控制台开启时写 stderr；静默模式（如 CLI 默认 `text` 输出）下改走落盘 JSON 日志，
/// 既不刷屏也不丢排障线索。
pub fn emit_diagnostic_line(line: &str) {
    if is_console_output_enabled() {
        eprintln!("{line}");
    } else if log_file_path().is_some() {
        log_json("debug", line, None);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSinkPresence {
    Present,
    Absent,
}

impl FileSinkPresence {
    fn current() -> Self {
        if log_file_path().is_some() {
            Self::Present
        } else {
            Self::Absent
        }
    }
}

fn should_emit_to_console(mode: u8, sink: FileSinkPresence) -> bool {
    match mode {
        CONSOLE_ENABLED => true,
        CONSOLE_SUPPRESSED => sink == FileSinkPresence::Absent,
        _ => false,
    }
}

fn write_console_if_enabled<W: Write>(
    line: &str,
    mode: u8,
    sink: FileSinkPresence,
    writer: &mut W,
) {
    if should_emit_to_console(mode, sink) {
        let _ = writeln!(writer, "{line}");
        let _ = writer.flush();
    }
}

/// 缺省写出路径（stdout，或经 [`set_stderr_output`] 改道的 stderr；+ 可选文件 sink），失败静默降级。
fn emit_stdout_and_file(line: &str) {
    let mode = CONSOLE_MODE.load(Ordering::SeqCst);
    let sink = FileSinkPresence::current();
    if should_emit_to_console(mode, sink) {
        let mut handle: Box<dyn Write> =
            if LOG_TO_STDERR.load(Ordering::SeqCst) || mode != CONSOLE_ENABLED {
                Box::new(std::io::stderr())
            } else {
                Box::new(std::io::stdout())
            };
        write_console_if_enabled(line, mode, sink, &mut handle);
        drop(handle);
    }
    append_to_file(line);
}

/// 携带结构化字段但不注入自定义 sink 的便捷入口（生产调用点用；等价于 `log_json_with_extras`
/// 加缺省 stdout/文件输出）。
pub fn log_json_with_fields(
    level: &str,
    message: &str,
    trace_id: Option<&str>,
    extras: &[(&str, serde_json::Value)],
) {
    write_json_line(level, message, trace_id, extras);
}

/// 写出单行 JSON（无 extras 的兼容入口，内部实现与 [`log_json`] 同源）。
fn write_json_line(
    level: &str,
    message: &str,
    trace_id: Option<&str>,
    extras: &[(&str, serde_json::Value)],
) {
    let line = build_json_line(level, message, trace_id, extras);
    emit_stdout_and_file(&line);
}

/// 追加一行到注入的日志文件；全程持锁，超限先轮转。任何异常都静默降级。
///
/// 并发安全（L3-A #3）：路径读取、长度判定、轮转与写入在同一把 Mutex 内完成；
/// 行尾 `\n` 与正文合并为**同一次** `write_all`，因此并发写不会产生交错行。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
fn append_to_file(line: &str) {
    let slot = log_file_slot();
    let Some(path) = slot.as_ref() else {
        return;
    };

    let mut payload = String::with_capacity(line.len() + 1);
    payload.push_str(line);
    payload.push('\n');
    let incoming = payload.len() as u64;

    if current_len(path) + incoming > LOG_FILE_MAX_BYTES && !rotate(path) {
        // 轮转失败：保留原文件、放弃本轮落盘（绝不 truncate 销毁既有日志）。
        return;
    }

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path.as_path())
    {
        let _ = file.write_all(payload.as_bytes());
        let _ = file.flush();
    } else {
        // 若打开失败，尝试再次创建父目录后重试一次
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.as_path())
            {
                let _ = file.write_all(payload.as_bytes());
                let _ = file.flush();
            }
        }
    }
}

/// 现有文件长度；不存在或不可读时按 0 处理（下一次直接新建）。
fn current_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// 轮转：把当前文件改名为 `<name>.1`（覆盖旧备份），返回是否成功。
///
/// 语义（L3-A #4）：**只做 rename**，失败返回 `false` 由调用方放弃本轮落盘；
/// 绝不 truncate —— 日志卷不可写/被占用时宁可丢这一行，也不销毁已落盘的证据。
fn rotate(path: &Path) -> bool {
    let backup = path.with_extension(rotated_extension(path));
    std::fs::rename(path, &backup).is_ok()
}

/// 轮转备份文件后缀（保留原扩展名语义：`pony-agent.log` → `pony-agent.log.1`）。
fn rotated_extension(path: &Path) -> String {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if !ext.is_empty() => format!("{ext}.1"),
        _ => "1".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 日志 sink 是进程级全局态，本模块单测必须串行（避免互相覆盖路径/轮转）。
    static LOG_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        LOG_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_log_path(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("pony-otel-log-{tag}-{stamp}.log"))
    }

    /// P3：父目录不存在时自动创建，并自检创建日志文件。
    #[test]
    fn set_log_file_path_creates_missing_parents_and_writes_self_check() {
        let _guard = lock();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let deeply_nested = std::env::temp_dir()
            .join(format!("pony-test-parent-dir-{stamp}"))
            .join("nested-subfolder")
            .join("pony-agent.log");

        assert!(!deeply_nested.parent().unwrap().exists());
        set_log_file_path(deeply_nested.clone());
        assert!(deeply_nested.parent().unwrap().exists(), "父目录必须被自动创建");
        assert!(deeply_nested.exists(), "日志文件必须存在（自检创建）");

        log_json("info", "log sink ready", None);
        let content = std::fs::read_to_string(&deeply_nested).expect("log readable");
        let first_line = content.lines().next().expect("first line exists");
        let parsed: serde_json::Value = serde_json::from_str(first_line).expect("valid json");
        assert_eq!(parsed["level"], "info");
        assert_eq!(parsed["message"], "log sink ready");

        let _ = std::fs::remove_dir_all(deeply_nested.parent().unwrap().parent().unwrap());
    }

    /// B240：extras 与 `message` 走**同一条脱敏流水线**。
    ///
    /// 缺陷回归：此前只有 `message` 过 `sanitize`，`params` / `error` 等结构化字段
    /// 明文进 stdout 与日志文件（home 路径、Bearer、裸 token、`apiKey` 形态全部泄露）。
    #[test]
    fn extras_are_sanitized_like_message() {
        let _guard = lock();
        let line = build_json_line(
            "warn",
            "provider failed with Bearer abcdefghijklmnop",
            None,
            &[
                // 典型 `params`：带 home 路径 + 裸 API key
                (
                    "params",
                    serde_json::json!({
                        "path": "/home/alice/pony-agent/secret.txt",
                        "apiKey": "sk-test-0123456789abcdefghijklmnop",
                        "reason": "Bearer abcdefghijklmnopqrstuvwxyz",
                        "nested": [{"token": "Bearer zzzzyyyyxxxx"}],
                    }),
                ),
                // 典型 `error`：字符串载荷同样必须脱敏
                (
                    "error",
                    serde_json::json!("request failed: Bearer aaaabbbbccccdddd"),
                ),
                // 数值型 extra 必须**保持 JSON number**（不得因脱敏退化成字符串）
                ("retry_count", serde_json::json!(3)),
            ],
        );
        let parsed: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        let params = &parsed["params"];
        assert_eq!(
            params["path"], "[USER_HOME]/pony-agent/secret.txt",
            "extras.params 的 home 路径必须脱敏，实际 = {params}"
        );
        assert!(
            !params["apiKey"].as_str().unwrap_or_default().contains("sk-live"),
            "extras.params 的 apiKey 值必须被替换，实际 = {params}"
        );
        assert_eq!(params["apiKey"], "[REDACTED_SECRET]");
        let reason = params["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("[REDACTED_SECRET]") && !reason.contains("abcdefghijklmnopqrstuvwxyz"),
            "extras 内嵌 Bearer 必须脱敏，实际 = {reason:?}"
        );
        let nested = params["nested"][0]["token"].as_str().unwrap_or_default();
        assert!(
            nested.contains("[REDACTED_SECRET]") && !nested.contains("zzzzyyyyxxxx"),
            "extras 嵌套数组里的 token 必须脱敏，实际 = {nested:?}"
        );
        let error = parsed["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("[REDACTED_SECRET]") && !error.contains("aaaabbbbccccdddd"),
            "extras.error 必须脱敏，实际 = {error:?}"
        );
        assert_eq!(parsed["retry_count"], 3, "数值型 extra 必须保持 number 类型");
        assert!(
            parsed["retry_count"].is_number(),
            "数值型 extra 不得被脱敏改写为字符串"
        );
    }

    /// L3-A #3：多线程并发写日志时，文件里每一行都必须是可解析的完整 JSON（不得交错）。
    #[test]
    fn concurrent_writes_produce_parseable_single_line_json() {
        let _guard = lock();
        let path = temp_log_path("concurrent");
        set_log_file_path(path.clone());

        let mut handles = Vec::new();
        for thread_index in 0..8 {
            handles.push(std::thread::spawn(move || {
                for line_index in 0..200 {
                    log_json(
                        "warn",
                        &format!("thread={thread_index} line={line_index}"),
                        Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                    );
                }
            }));
        }
        for handle in handles {
            handle.join().expect("writer thread must not panic");
        }

        let content = std::fs::read_to_string(&path).expect("log file readable");
        let lines: Vec<&str> = content.lines().collect();
        assert!(
            lines.len() >= 8 * 200,
            "至少应写入 1600 行，实际 {}",
            lines.len()
        );
        // 全局 sink 是进程级单槽：并行测试（其他模块也在写日志）会把各自的行写进同一文件。
        // 本用例的结构性不变量 = ①每一行都是完整 JSON（交错/截断必被抓）；②本用例的
        // 8×200 行一条不少且 level 恒为 warn。外来行不参与 level 判定——否则断言实际在检
        // 「同一文件里只有本用例写过日志」这一非契约前提（B146）。
        let mut own_lines = 0_usize;
        for (index, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|err| {
                panic!("L3-A#3：第 {index} 行不是完整 JSON（并发写交错）：{line} / {err}")
            });
            let message = parsed["message"].as_str().unwrap_or_default();
            if message.starts_with("thread=") {
                own_lines += 1;
                assert_eq!(
                    parsed["level"], "warn",
                    "第 {index} 行 level 字段异常（本用例只写 warn）"
                );
            }
        }
        assert_eq!(own_lines, 8 * 200, "本用例写入行数必须完整（无丢行）");

        let _ = std::fs::remove_file(&path);
    }

    /// L3-A #4：轮转 rename 失败时**不得** truncate 既有日志（只放弃本轮落盘）。
    #[test]
    fn rotation_failure_keeps_existing_log_intact() {
        let _guard = lock();
        let path = temp_log_path("rotate-fail");
        std::fs::write(&path, "EXISTING-LOG-LINE\n").expect("seed log");

        // 让备份目标成为「非空目录」⇒ rename 在类 unix 上返回 EISDIR/ENOTEMPTY。
        let backup = path.with_extension(rotated_extension(&path));
        std::fs::create_dir_all(&backup).expect("mkdir backup");
        std::fs::write(backup.join("keep.txt"), "keep").expect("seed backup content");

        assert!(!rotate(&path), "rename 到非空目录必须失败");
        let content = std::fs::read_to_string(&path).expect("原文件必须仍可读");
        assert_eq!(
            content, "EXISTING-LOG-LINE\n",
            "L3-A#4：轮转失败时原日志必须原样保留（严禁 truncate 销毁）"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&backup);
    }

    /// C4.2：写入超限时轮转为 `.1`，新旧文件都保留且内容完整。
    #[test]
    fn rotation_creates_backup_and_keeps_writing() {
        let _guard = lock();
        let path = temp_log_path("rotate");
        std::fs::write(&path, vec![b'x'; LOG_FILE_MAX_BYTES as usize - 16])
            .expect("seed near-limit log");
        set_log_file_path(path.clone());

        log_json("warn", "after rotation", None);

        let backup = path.with_extension(rotated_extension(&path));
        assert!(backup.exists(), "超限后必须产生轮转备份文件");
        assert_eq!(
            std::fs::metadata(&backup).expect("backup meta").len(),
            LOG_FILE_MAX_BYTES - 16,
            "备份文件必须完整保留轮转前内容"
        );
        let current = std::fs::read_to_string(&path).expect("new log readable");
        let parsed: serde_json::Value =
            serde_json::from_str(current.trim_end()).expect("轮转后的新文件必须是合法 JSON 行");
        assert_eq!(parsed["message"], "after rotation");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);
    }

    #[test]
    fn emit_diagnostic_line_writes_debug_json_to_file_when_suppressed() {
        struct RestoreGuard {
            prev_path: Option<PathBuf>,
            dir: PathBuf,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                set_console_output(ConsoleOutput::Enabled);
                if let Some(p) = self.prev_path.take() {
                    set_log_file_path(p);
                } else {
                    *log_file_slot() = None;
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let _guard = lock();
        let dir = std::env::temp_dir().join(format!(
            "pony-diag-line-test-{}",
            std::process::id()
        ));
        let log_path = dir.join("pony-agent.log");
        let _ = std::fs::remove_dir_all(&dir);
        let _restore = RestoreGuard {
            prev_path: log_file_path(),
            dir,
        };
        set_log_file_path(&log_path);
        set_console_output(ConsoleOutput::Suppressed);

        emit_diagnostic_line("[pony-provider] decision:start mode=stream");

        let content = std::fs::read_to_string(&log_path).expect("log file must exist");
        let last_line = content.lines().last().expect("at least one log line");
        let parsed: serde_json::Value =
            serde_json::from_str(last_line).expect("diagnostic line must be JSON");
        assert_eq!(parsed["level"], "debug");
        assert_eq!(parsed["message"], "[pony-provider] decision:start mode=stream");
    }

    #[test]
    fn suppressed_console_output_still_persists_to_log_file() {
        struct RestoreGuard {
            prev_path: Option<PathBuf>,
            dir: PathBuf,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                set_console_output(ConsoleOutput::Enabled);
                if let Some(p) = self.prev_path.take() {
                    set_log_file_path(p);
                } else {
                    *log_file_slot() = None;
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let _guard = lock();
        let dir = std::env::temp_dir().join(format!(
            "pony-otel-suppressed-{}",
            std::process::id()
        ));
        let log_path = dir.join("suppressed.log");
        let _ = std::fs::remove_dir_all(&dir);
        let _restore = RestoreGuard {
            prev_path: log_file_path(),
            dir,
        };
        set_log_file_path(&log_path);
        set_console_output(ConsoleOutput::Suppressed);
        log_json("info", "suppressed-console-file-check", None);
        let written = std::fs::read_to_string(&log_path).expect("log file must exist");
        assert!(written.contains("suppressed-console-file-check"));
    }

    #[test]
    fn suppressed_strict_does_not_fallback_to_console_without_file_sink() {
        struct RestoreGuard {
            prev_path: Option<PathBuf>,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                set_console_output(ConsoleOutput::Enabled);
                if let Some(p) = self.prev_path.take() {
                    set_log_file_path(p);
                } else {
                    *log_file_slot() = None;
                }
            }
        }

        let _guard = lock();
        let _restore = RestoreGuard {
            prev_path: log_file_path(),
        };
        *log_file_slot() = None;
        set_console_output(ConsoleOutput::SuppressedStrict);
        assert!(!is_console_output_enabled());

        let mut buf = Vec::new();
        write_console_if_enabled(
            r#"{"level":"info","message":"must-not-leak"}"#,
            CONSOLE_MODE.load(Ordering::SeqCst),
            FileSinkPresence::current(),
            &mut buf,
        );
        assert!(
            buf.is_empty(),
            "SuppressedStrict without file sink must not leak any bytes to console"
        );

        // Contrast: regular Suppressed without file sink still falls back to stderr for diagnostics.
        set_console_output(ConsoleOutput::Suppressed);
        write_console_if_enabled(
            r#"{"level":"info","message":"fallback"}"#,
            CONSOLE_MODE.load(Ordering::SeqCst),
            FileSinkPresence::current(),
            &mut buf,
        );
        assert!(
            String::from_utf8_lossy(&buf).contains("fallback"),
            "Suppressed without file sink preserves legacy stderr fallback"
        );
    }
}

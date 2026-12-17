//! P0 事故验收：**退出提示不得撒谎**（启动预检已由 ADR 0107 §5 P1 退役）。
//!
//! 事故现场（真实，用户复现过）：
//! 1. 第二个 `pony` TUI 抢不到 `sessions.db.lock` → 静默降级只读（只往被 dup2 到
//!    `tui-runtime.log` 的 stderr 打一句）→ 每轮提交失败，会话**根本没落库**；
//! 2. 退出时仍打印 `pony resume <id>`；用户照跑只得到「尚无历史记录」+ 只读报错。
//!
//! 本文件锁定三件事（只测纯函数与事实采集，不做终端仿真）：
//! - `resume_hint_block_with_evidence`：未落库**不**产出续接命令；已落库才产出；
//!   运行期保存失败必须把「数据可能丢失」说给用户；
//! - 启动预检 `startup_permission` 已随 ADR 0107 §5 P1 退役（多进程可写后不再有
//!   「第二实例必须拒绝启动」的语义）；
//! - `session_persistence_evidence`：真库真数据（XDG 沙箱），已建会话判 `Persisted`，
//!   陌生 id 判 `NotPersisted`。

use pony_tui as tui;

use pony_agent_core::agent::session::SessionStore;
use tui::persistence_status::session_persistence_evidence;
use tui::PersistenceEvidence;

const LOG_HINT: &str = "/home/dm/.pony-agent/tui-logs/tui-runtime.log";

#[test]
fn unpersisted_session_gets_no_resume_command_and_discloses_data_loss() {
    let block = tui::resume_hint_block_with_evidence(
        "pa_01a1bfd4-nope",
        false,
        PersistenceEvidence::NotPersisted,
        true,
        LOG_HINT,
    );
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "未落库且发生保存失败时必须保留 3 行完整披露，实际 = {lines:?}"
    );
    assert!(
        !block.contains("pony resume"),
        "未落库的会话**不得**给出续接命令（那是假承诺，用户照做只会开一个空会话），实际 = {block:?}"
    );
    assert!(
        block.contains("未落库"),
        "必须明确说「未落库」，实际 = {block:?}"
    );
    assert!(
        block.contains("数据可能丢失"),
        "运行期保存失败必须把「数据可能丢失」说给用户，实际 = {block:?}"
    );
    assert!(
        block.contains(LOG_HINT),
        "必须告诉用户去哪看原因（运行日志），实际 = {block:?}"
    );

    let incomplete = tui::resume_hint_block_with_evidence(
        "pa_01a1bfd4-nope",
        true,
        PersistenceEvidence::NotPersisted,
        true,
        LOG_HINT,
    );
    let incomplete_lines: Vec<&str> = incomplete.lines().collect();
    assert_eq!(
        incomplete_lines.len(),
        4,
        "NotPersisted + save_failure=true + restore_incomplete=true 必须恰好 4 行，实际 = {incomplete_lines:?}"
    );
    assert!(
        incomplete_lines[3].contains("reset"),
        "末行必须包含 `reset` 手工恢复命令，实际 = {:?}",
        incomplete_lines[3]
    );
}

#[test]
fn unpersisted_without_save_failure_is_concise_and_user_facing() {
    let block = tui::resume_hint_block_with_evidence(
        "pa_zero_turn",
        false,
        PersistenceEvidence::NotPersisted,
        false,
        LOG_HINT,
    );
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(
        lines,
        vec!["本次未产生新会话，已退出。"],
        "NotPersisted + save_failure=false + restore_incomplete=false 必须恰好 1 行简洁文案，实际 = {block:?}"
    );
    assert!(!block.contains("pony resume"), "实际 = {block:?}");
    assert!(
        !block.contains("数据可能丢失"),
        "没有保存失败时不得乱报数据丢失（会制造假警报），实际 = {block:?}"
    );
    assert!(
        !block.contains("pa_zero_turn"),
        "未产生新会话的正常退出不得暴露内部 session_id，实际 = {block:?}"
    );
    assert!(
        !block.contains(LOG_HINT),
        "未产生新会话的正常退出不得暴露运行日志路径，实际 = {block:?}"
    );

    let incomplete = tui::resume_hint_block_with_evidence(
        "pa_zero_turn",
        true,
        PersistenceEvidence::NotPersisted,
        false,
        LOG_HINT,
    );
    let incomplete_lines: Vec<&str> = incomplete.lines().collect();
    assert_eq!(
        incomplete_lines.len(),
        2,
        "NotPersisted + save_failure=false + restore_incomplete=true 必须恰好 2 行，实际 = {incomplete_lines:?}"
    );
    assert_eq!(
        incomplete_lines[0], "本次未产生新会话，已退出。",
        "首行必须为简洁退出文案，实际 = {:?}",
        incomplete_lines[0]
    );
    assert!(
        incomplete_lines[1].contains("reset"),
        "第二行必须包含 `reset` 恢复命令，实际 = {:?}",
        incomplete_lines[1]
    );
}

#[test]
fn persisted_session_gets_copy_pastable_resume_command() {
    let block = tui::resume_hint_block_with_evidence(
        "pa_real",
        false,
        PersistenceEvidence::Persisted,
        false,
        LOG_HINT,
    );
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(
        lines,
        vec!["继续该会话请运行：", "pony resume pa_real"],
        "Persisted + restore_incomplete=false 必须恰好 2 行且第二行严格为纯命令，实际 = {block:?}"
    );
    assert!(
        !block.contains("数据可能丢失"),
        "没有保存失败时不得夹带数据丢失警告，实际 = {block:?}"
    );

    let incomplete = tui::resume_hint_block_with_evidence(
        "pa_real",
        true,
        PersistenceEvidence::Persisted,
        false,
        LOG_HINT,
    );
    let incomplete_lines: Vec<&str> = incomplete.lines().collect();
    assert_eq!(
        incomplete_lines.len(),
        3,
        "Persisted + restore_incomplete=true 必须恰好 3 行，实际 = {incomplete_lines:?}"
    );
    assert_eq!(
        incomplete_lines[1], "pony resume pa_real",
        "第二行必须严格为纯命令，实际 = {:?}",
        incomplete_lines[1]
    );
    assert!(
        incomplete_lines[2].contains("reset"),
        "第三行必须包含 `reset` 恢复命令，实际 = {:?}",
        incomplete_lines[2]
    );
}

#[test]
fn save_failure_is_disclosed_even_when_session_is_persisted() {
    let block = tui::resume_hint_block_with_evidence(
        "pa_real",
        false,
        PersistenceEvidence::Persisted,
        true,
        LOG_HINT,
    );
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "Persisted + save_failure=true + restore_incomplete=false 必须为 3 行，实际 = {lines:?}"
    );
    assert_eq!(
        lines[1], "pony resume pa_real",
        "已落库仍要给可整行复制的纯续接命令，实际 = {:?}",
        lines[1]
    );
    assert!(
        lines[2].contains("数据可能丢失"),
        "已落库但运行期保存失败时，必须说明「数据可能丢失」（最近几轮可能没落盘），实际 = {:?}",
        lines[2]
    );
}

#[test]
fn terminal_recovery_line_stays_last_in_both_branches() {
    for evidence in [
        PersistenceEvidence::Persisted,
        PersistenceEvidence::NotPersisted,
    ] {
        let block = tui::resume_hint_block_with_evidence("pa_x", true, evidence, true, LOG_HINT);
        let last = block.lines().last().unwrap_or_default();
        assert!(
            last.contains("reset"),
            "终端自救命令必须排在最后（{evidence:?}），实际 = {block:?}"
        );
    }
}

#[test]
fn legacy_hint_block_contract_matches_two_line_format() {
    assert_eq!(
        tui::resume_hint_block("session-abcd1234", false),
        "继续该会话请运行：\npony resume session-abcd1234",
        "老调用点契约应与两行续接格式保持一致"
    );
}

#[test]
fn persistence_evidence_reads_the_real_session_database() {
    // 沙箱：绝不读写用户真实 `~/.local/share/PonyAgent/sessions.db`。
    let sandbox = std::env::temp_dir().join(format!(
        "pony-hint-truth-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&sandbox).expect("create sandbox");
    // 反例目录：模拟「只靠平台环境变量重定向」的旧口径。在 Linux 上 `dirs::data_local_dir()`
    // 会读 `XDG_DATA_HOME` 落进这里；在 Windows 上 known-folder API 不读它们，会落到**真实**
    // 用户库（见下方 `PONY_AGENT_DATA_DIR` 旁路）。两种情况都必须被下面的「反例目录不得出现」
    // 断言排除，用例才真正证明沙箱生效，而不是碰巧绿。
    let decoy = sandbox.join("decoy-platform-default");
    std::fs::create_dir_all(&decoy).expect("create decoy");
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &decoy);
        std::env::set_var("HOME", &decoy);
        std::env::set_var("LOCALAPPDATA", &decoy);
        // Windows 上 `dirs::data_local_dir()` 走 known-folder API，**不读**上面三个变量，
        // 仅靠它们沙箱会失效（本用例在 Windows 全量首跑实测红：真库落在
        // `%LOCALAPPDATA%\PonyAgent\sessions.db`，沙箱目录里没有）。`PONY_AGENT_DATA_DIR`
        // 是产品侧为集成测试留的显式旁路（未设置时默认路径行为不变）。
        std::env::set_var("PONY_AGENT_DATA_DIR", &sandbox);
    }

    let session_id = "pa_truthfulness_0001";
    {
        let mut store = SessionStore::new();
        store.append_turn(Some(session_id), "用户问题", "助手回答", None, vec![]);
    }
    let db_path = sandbox.join("PonyAgent").join("sessions.db");
    assert!(
        db_path.exists(),
        "前置条件：会话库应落在沙箱里（{}），否则本用例会污染真实库",
        db_path.display()
    );
    assert!(
        !decoy.join("PonyAgent").join("sessions.db").exists(),
        "PONY_AGENT_DATA_DIR 必须优先于平台默认数据目录（旧口径会把库落进 {}）",
        decoy.join("PonyAgent").join("sessions.db").display()
    );
    let _ = std::fs::remove_file(sandbox.join("PonyAgent").join("sessions.db.lock"));

    assert_eq!(
        session_persistence_evidence(session_id),
        PersistenceEvidence::Persisted,
        "真的落过库的会话必须判 Persisted（否则用户拿不到续接命令）"
    );
    assert_eq!(
        session_persistence_evidence("pa_01a1bfd4-not-in-db"),
        PersistenceEvidence::NotPersisted,
        "库里没有的 id 必须判 NotPersisted（这正是用户现场丢失的那个会话）"
    );

    let _ = std::fs::remove_dir_all(&sandbox);
}

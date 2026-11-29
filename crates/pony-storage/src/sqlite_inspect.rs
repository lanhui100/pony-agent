//! 只读 SQLite 会话库自检入口（供 `pony-cli` 等 L5 宿主使用，避免宿主直连 `rusqlite`）。

use std::path::Path;

/// 只读校验指定路径是否为合法的 PonyAgent 会话 SQLite 库（含 `sessions` 表/视图）。
pub fn verify_session_db_readable(path: &Path) -> Result<(), String> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|error| format!("无法以只读方式打开 {}：{error}", path.display()))?;
    let has_sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','view') AND name = 'sessions'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("{} 结构自检失败：{error}", path.display()))?;
    if has_sessions == 0 {
        return Err(format!(
            "{} 不是 PonyAgent 会话库（缺 sessions 表）",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_session_db_readable;

    #[test]
    fn verify_session_db_readable_checks_sessions_table() {
        let dir = std::env::temp_dir().join(format!(
            "pony-sqlite-inspect-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let empty_db = dir.join("empty.db");
        let valid_db = dir.join("valid.db");
        let _ = std::fs::remove_file(&empty_db);
        let _ = std::fs::remove_file(&valid_db);

        {
            let _c1 = rusqlite::Connection::open(&empty_db).expect("create empty db");
            let c2 = rusqlite::Connection::open(&valid_db).expect("create valid db");
            c2.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)", [])
                .expect("create sessions table");
        }

        let err = verify_session_db_readable(&empty_db).expect_err("empty db must fail");
        assert!(err.contains("缺 sessions 表"), "unexpected err: {err}");
        verify_session_db_readable(&valid_db).expect("valid db must pass");

        let _ = std::fs::remove_file(&empty_db);
        let _ = std::fs::remove_file(&valid_db);
        let _ = std::fs::remove_dir(&dir);
    }
}

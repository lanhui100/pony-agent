//! PostgreSQL `SessionBackend` 适配层（Step 3，`remote-storage` feature）。
//!
//! 复用 `postgres.rs` 的 `PostgresConnectionConfig`、`PostgresQueryExecutor`、`SqlParam`
//! 与 `validate_pg_identifier`，使用双引号限定 `"schema"."table"`，实现租户隔离的
//! `SessionBackend`（支持 `upsert_session`、`load_session_targeted`、`remove_session`、
//! `load_store`、`save_store` 与单调版本追踪）。

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use pony_protocol::capability_types::{McpSourceSnapshot, SkillSourceSnapshot};

use crate::remote_storage::postgres::{
    redact_dsn, validate_pg_identifier, PostgresConnectionConfig, PostgresQueryExecutor, SqlParam,
};
use crate::session::{
    AttachmentAssetMap, PersistedStore, SessionAttachmentIndex, SessionBackend, SessionState,
    TargetedSessionLoad,
};

/// PostgreSQL 会话后端配置（`Debug` 自动脱敏 DSN 凭证）。
#[derive(Clone)]
pub struct PostgresBackendConfig {
    pub connection: PostgresConnectionConfig,
    pub tenant_id: String,
    pub sessions_table: String,
}

impl fmt::Debug for PostgresBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresBackendConfig")
            .field("dsn", &redact_dsn(&self.connection.dsn))
            .field("schema", &self.connection.schema)
            .field("tenant_id", &self.tenant_id)
            .field("sessions_table", &self.sessions_table)
            .finish()
    }
}

impl PostgresBackendConfig {
    pub fn new(
        connection: PostgresConnectionConfig,
        tenant_id: impl Into<String>,
        sessions_table: impl Into<String>,
    ) -> Result<Self, String> {
        connection.validate()?;
        let tenant_id = tenant_id.into();
        if tenant_id.trim().is_empty() {
            return Err("postgres tenant_id cannot be empty".to_string());
        }
        let sessions_table = sessions_table.into();
        validate_pg_identifier(&sessions_table, "sessions_table")?;
        Ok(Self {
            connection,
            tenant_id,
            sessions_table,
        })
    }

    /// 返回经双引号安全限定的 `"schema"."table"` 标识符，防保留关键字冲突。
    #[must_use]
    pub fn qualified_table(&self) -> String {
        format!("\"{}\".\"{}\"", self.connection.schema, self.sessions_table)
    }
}

/// 基于可插拔 [`PostgresQueryExecutor`] 的多租户 `SessionBackend` 适配器。
pub struct PostgresSessionBackend {
    config: PostgresBackendConfig,
    executor: Arc<dyn PostgresQueryExecutor>,
}

impl fmt::Debug for PostgresSessionBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresSessionBackend")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl PostgresSessionBackend {
    #[must_use]
    pub fn new(
        config: PostgresBackendConfig,
        executor: Arc<dyn PostgresQueryExecutor>,
    ) -> Self {
        Self { config, executor }
    }

    #[must_use]
    pub fn config(&self) -> &PostgresBackendConfig {
        &self.config
    }

    /// 生成建表 DDL（租户 + 会话复合主键，双引号限定表名）。
    #[must_use]
    pub fn bootstrap_ddl(&self) -> String {
        let table = self.config.qualified_table();
        format!(
            "CREATE TABLE IF NOT EXISTS {table} (\
             tenant_id TEXT NOT NULL, \
             session_id TEXT NOT NULL, \
             version BIGINT NOT NULL DEFAULT 1, \
             payload_json TEXT NOT NULL, \
             PRIMARY KEY (tenant_id, session_id))"
        )
    }

    /// 显式初始化表结构。
    pub fn ensure_schema(&self) -> Result<(), String> {
        let ddl = self.bootstrap_ddl();
        self.executor.execute(&ddl, &[]).map(|_| ())
    }
}

impl SessionBackend for PostgresSessionBackend {
    fn load_store(&self) -> Option<PersistedStore> {
        let table = self.config.qualified_table();
        let sql = format!(
            "SELECT session_id FROM {table} WHERE tenant_id = $1 ORDER BY session_id ASC"
        );
        let session_ids = self
            .executor
            .query_text_column(&sql, &[SqlParam::Text(self.config.tenant_id.clone())])
            .ok()?;
        let mut store = PersistedStore::default();
        for sid in session_ids {
            if let TargetedSessionLoad::Loaded(state) = self.load_session_targeted(&sid) {
                store.sessions.insert(sid, *state);
            }
        }
        Some(store)
    }

    fn save_store(&self, store: &PersistedStore) -> Result<(), String> {
        for (session_id, session) in &store.sessions {
            if !self.upsert_session(session_id, session) {
                return Err(format!(
                    "failed to persist session `{session_id}` to postgres backend"
                ));
            }
        }
        Ok(())
    }

    fn attachment_root(&self) -> Option<PathBuf> {
        None
    }

    fn skip_default_workspace_bootstrap(&self) -> bool {
        true
    }

    fn supports_targeted_session_load(&self) -> bool {
        true
    }

    fn session_version(&self, session_id: &str) -> Option<u64> {
        let table = self.config.qualified_table();
        let sql = format!(
            "SELECT CAST(version AS TEXT) FROM {table} WHERE tenant_id = $1 AND session_id = $2"
        );
        let value = self
            .executor
            .query_optional_text(
                &sql,
                &[
                    SqlParam::Text(self.config.tenant_id.clone()),
                    SqlParam::Text(session_id.to_string()),
                ],
            )
            .ok()??;
        value.parse::<u64>().ok()
    }

    fn load_session_targeted(&self, session_id: &str) -> TargetedSessionLoad {
        let table = self.config.qualified_table();
        let sql = format!(
            "SELECT payload_json FROM {table} WHERE tenant_id = $1 AND session_id = $2"
        );
        let Ok(payload_opt) = self.executor.query_optional_text(
            &sql,
            &[
                SqlParam::Text(self.config.tenant_id.clone()),
                SqlParam::Text(session_id.to_string()),
            ],
        ) else {
            return TargetedSessionLoad::Unsupported;
        };
        let Some(payload) = payload_opt else {
            return TargetedSessionLoad::NotFound;
        };
        match serde_json::from_str::<SessionState>(&payload) {
            Ok(state) => TargetedSessionLoad::Loaded(Box::new(state)),
            Err(_) => TargetedSessionLoad::NotFound,
        }
    }

    fn upsert_session(&self, session_id: &str, session: &SessionState) -> bool {
        let Ok(payload) = serde_json::to_string(session) else {
            return false;
        };
        let table = self.config.qualified_table();
        let sql = format!(
            "INSERT INTO {table} (tenant_id, session_id, version, payload_json) \
             VALUES ($1, $2, 1, $3) \
             ON CONFLICT (tenant_id, session_id) \
             DO UPDATE SET version = {table}.version + 1, payload_json = EXCLUDED.payload_json"
        );
        self.executor
            .execute(
                &sql,
                &[
                    SqlParam::Text(self.config.tenant_id.clone()),
                    SqlParam::Text(session_id.to_string()),
                    SqlParam::Text(payload),
                ],
            )
            .is_ok()
    }

    fn remove_session(
        &self,
        session_id: &str,
        _attachment_assets: &AttachmentAssetMap,
        _session_attachment_index: &SessionAttachmentIndex,
        _mcp_source_snapshots: &HashMap<String, McpSourceSnapshot>,
        _skill_source_snapshots: &HashMap<String, SkillSourceSnapshot>,
    ) -> bool {
        let table = self.config.qualified_table();
        let sql = format!("DELETE FROM {table} WHERE tenant_id = $1 AND session_id = $2");
        self.executor
            .execute(
                &sql,
                &[
                    SqlParam::Text(self.config.tenant_id.clone()),
                    SqlParam::Text(session_id.to_string()),
                ],
            )
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct MockPgSessionExec {
        rows: Mutex<BTreeMap<(String, String), (u64, String)>>,
    }

    impl PostgresQueryExecutor for MockPgSessionExec {
        fn query_optional_text(
            &self,
            sql: &str,
            params: &[SqlParam],
        ) -> Result<Option<String>, String> {
            let guard = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if sql.starts_with("SELECT CAST(version AS TEXT)") {
                let (SqlParam::Text(t), SqlParam::Text(s)) = (&params[0], &params[1]) else {
                    return Ok(None);
                };
                return Ok(guard
                    .get(&(t.clone(), s.clone()))
                    .map(|(v, _)| v.to_string()));
            }
            if sql.starts_with("SELECT payload_json") {
                let (SqlParam::Text(t), SqlParam::Text(s)) = (&params[0], &params[1]) else {
                    return Ok(None);
                };
                return Ok(guard.get(&(t.clone(), s.clone())).map(|(_, p)| p.clone()));
            }
            Ok(None)
        }

        fn query_text_column(&self, sql: &str, params: &[SqlParam]) -> Result<Vec<String>, String> {
            let guard = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if sql.starts_with("SELECT session_id") {
                let SqlParam::Text(t) = &params[0] else {
                    return Ok(Vec::new());
                };
                return Ok(guard
                    .keys()
                    .filter(|(tenant, _)| tenant == t)
                    .map(|(_, sid)| sid.clone())
                    .collect());
            }
            Ok(Vec::new())
        }

        fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String> {
            let mut guard = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if sql.starts_with("INSERT INTO") {
                let (SqlParam::Text(t), SqlParam::Text(s), SqlParam::Text(p)) =
                    (&params[0], &params[1], &params[2])
                else {
                    return Ok(0);
                };
                let key = (t.clone(), s.clone());
                let next_ver = guard.get(&key).map(|(v, _)| v + 1).unwrap_or(1);
                guard.insert(key, (next_ver, p.clone()));
                return Ok(1);
            }
            if sql.starts_with("DELETE FROM") {
                let (SqlParam::Text(t), SqlParam::Text(s)) = (&params[0], &params[1]) else {
                    return Ok(0);
                };
                return Ok(u64::from(guard.remove(&(t.clone(), s.clone())).is_some()));
            }
            Ok(0)
        }

        fn run_in_transaction(
            &self,
            f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
        ) -> Result<(), String> {
            let mut guard = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            let staged = MockPgSessionExec {
                rows: Mutex::new(guard.clone()),
            };
            match f(&staged) {
                Ok(()) => {
                    *guard = staged.rows.into_inner().unwrap_or_else(|e| e.into_inner());
                    Ok(())
                }
                Err(err) => Err(err),
            }
        }
    }

    fn sample_session(id: &str, title: &str) -> SessionState {
        serde_json::from_value(serde_json::json!({
            "conversationId": id,
            "title": title,
            "summary": "",
            "history": [],
            "turnCount": 0,
            "updatedAtMs": 1_700_000_000_000u64
        }))
        .expect("sample session")
    }

    #[test]
    fn postgres_session_backend_enforces_tenant_isolation_and_versioning() {
        let conn = PostgresConnectionConfig::new("postgres://user:topsecret@db.local:5432/pony")
            .expect("conn");
        let cfg_a =
            PostgresBackendConfig::new(conn.clone(), "tenant-a", "session").expect("a");
        let cfg_b = PostgresBackendConfig::new(conn, "tenant-b", "session").expect("b");
        assert!(!format!("{cfg_a:?}").contains("topsecret"));
        assert_eq!(cfg_a.qualified_table(), "\"public\".\"session\"");

        let exec: Arc<dyn PostgresQueryExecutor> = Arc::new(MockPgSessionExec::default());
        let backend_a = PostgresSessionBackend::new(cfg_a, Arc::clone(&exec));
        let backend_b = PostgresSessionBackend::new(cfg_b, exec);
        assert!(backend_a.bootstrap_ddl().contains("\"public\".\"session\""));

        let s = sample_session("s1", "Tenant A Session");
        assert!(backend_a.upsert_session("s1", &s));
        assert_eq!(backend_a.session_version("s1"), Some(1));
        assert!(backend_a.upsert_session("s1", &s));
        assert_eq!(backend_a.session_version("s1"), Some(2));

        // Tenant B cannot see Tenant A's session
        assert!(matches!(
            backend_b.load_session_targeted("s1"),
            TargetedSessionLoad::NotFound
        ));
        assert!(matches!(
            backend_a.load_session_targeted("s1"),
            TargetedSessionLoad::Loaded(loaded) if loaded.title == "Tenant A Session"
        ));

        let loaded_store = backend_a.load_store().expect("load_store");
        assert!(loaded_store.sessions.contains_key("s1"));
        assert!(backend_b
            .load_store()
            .expect("load_store b")
            .sessions
            .is_empty());
    }
}

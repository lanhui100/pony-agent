//! PostgreSQL 参数化 SQL 契约与可插拔 `StoragePort` / `SessionSnapshotPort` 接缝。
//!
//! 设计原则：
//! - 严格参数化 SQL（`$1`/`$2`/`$3` 占位符，绝不拼接用户数据），表名与 schema 强制白名单校验防 SQL 注入；
//! - 通过 `PostgresQueryExecutor` 接缝解耦底层驱动（可无缝注入 `tokio-postgres`/`sqlx` 或合约测试执行器），
//!   确保上层业务基于 `dyn StoragePort` / `dyn SessionSnapshotPort` 零改动切换后端；
//! - 手写 `Debug` 彻底脱敏 DSN 中的 userinfo 密码与查询参数密码（`password`/`sslpassword`/`passfile`）。

use crate::storage_port::{BlobPort, SessionSnapshotPort, StoragePort};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

/// 单条会话快照最大 JSON 载荷（16 MiB）。
pub const MAX_POSTGRES_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
/// 会话 ID 最大长度。
pub const MAX_SESSION_ID_LEN: usize = 256;

/// 参数化 SQL 绑定值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlParam {
    Text(String),
    BigInt(i64),
}

/// PostgreSQL 连接与表契约配置（手写 `Debug` 脱敏 DSN 凭据）。
#[derive(Clone)]
pub struct PostgresConnectionConfig {
    pub dsn: String,
    pub schema: String,
    pub table_name: String,
    pub max_payload_bytes: usize,
}

impl fmt::Debug for PostgresConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresConnectionConfig")
            .field("dsn", &redact_dsn(&self.dsn))
            .field("schema", &self.schema)
            .field("table_name", &self.table_name)
            .field("max_payload_bytes", &self.max_payload_bytes)
            .finish()
    }
}

impl PostgresConnectionConfig {
    pub fn new(dsn: impl Into<String>) -> Result<Self, String> {
        let cfg = Self {
            dsn: dsn.into(),
            schema: "public".to_string(),
            table_name: "pony_session_snapshots".to_string(),
            max_payload_bytes: MAX_POSTGRES_SNAPSHOT_BYTES,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_schema_and_table(
        mut self,
        schema: impl Into<String>,
        table_name: impl Into<String>,
    ) -> Result<Self, String> {
        self.schema = schema.into();
        self.table_name = table_name.into();
        self.validate()?;
        Ok(self)
    }

    pub fn with_max_payload_bytes(mut self, max_bytes: usize) -> Result<Self, String> {
        self.max_payload_bytes = max_bytes;
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), String> {
        let parsed = Url::parse(self.dsn.trim())
            .map_err(|err| format!("invalid PostgreSQL DSN: {err}"))?;
        if parsed.scheme() != "postgres" && parsed.scheme() != "postgresql" {
            return Err(format!(
                "unsupported PostgreSQL DSN scheme `{}` (expected postgres or postgresql)",
                parsed.scheme()
            ));
        }
        if parsed.host_str().is_none() {
            return Err("PostgreSQL DSN missing host".to_string());
        }
        validate_pg_identifier(&self.schema, "schema")?;
        validate_pg_identifier(&self.table_name, "table_name")?;
        if self.max_payload_bytes == 0 || self.max_payload_bytes > MAX_POSTGRES_SNAPSHOT_BYTES {
            return Err(format!(
                "max_payload_bytes must be within 1..={MAX_POSTGRES_SNAPSHOT_BYTES}"
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_pg_identifier(raw: &str, field: &str) -> Result<(), String> {
    if raw.is_empty() || raw.len() > 63 {
        return Err(format!("{field} must be 1..=63 characters"));
    }
    let mut chars = raw.chars();
    let first = chars.next().ok_or_else(|| format!("{field} is empty"))?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!(
            "{field} `{raw}` must start with ASCII letter or underscore"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "{field} `{raw}` contains invalid SQL identifier characters"
        ));
    }
    Ok(())
}

pub(crate) fn redact_dsn(dsn: &str) -> String {
    let Ok(mut parsed) = Url::parse(dsn.trim()) else {
        return "[INVALID_DSN]".to_string();
    };
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                if matches!(lower.as_str(), "password" | "sslpassword" | "passfile") {
                    (k.into_owned(), "REDACTED".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    parsed.to_string()
}

/// 参数化 SQL 语句契约（所有动态数据均通过 `$1`/`$2`/`$3` 绑定，杜绝拼接注入）。
#[derive(Debug, Clone)]
pub struct PostgresSqlContract {
    qualified_table: String,
}

impl PostgresSqlContract {
    pub fn from_config(config: &PostgresConnectionConfig) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            qualified_table: format!("\"{}\".\"{}\"", config.schema, config.table_name),
        })
    }

    #[must_use]
    pub fn qualified_table(&self) -> &str {
        &self.qualified_table
    }

    #[must_use]
    pub fn ddl_create_table_sql(&self) -> String {
        format!(
            "CREATE TABLE IF NOT EXISTS {} (session_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at_ms BIGINT NOT NULL)",
            self.qualified_table
        )
    }

    #[must_use]
    pub fn select_snapshot_sql(&self) -> String {
        format!(
            "SELECT payload_json FROM {} WHERE session_id = $1",
            self.qualified_table
        )
    }

    #[must_use]
    pub fn upsert_snapshot_sql(&self) -> String {
        format!(
            "INSERT INTO {} (session_id, payload_json, updated_at_ms) VALUES ($1, $2, $3) \
             ON CONFLICT (session_id) DO UPDATE SET payload_json = EXCLUDED.payload_json, updated_at_ms = EXCLUDED.updated_at_ms",
            self.qualified_table
        )
    }

    #[must_use]
    pub fn delete_snapshot_sql(&self) -> String {
        format!(
            "DELETE FROM {} WHERE session_id = $1",
            self.qualified_table
        )
    }

    #[must_use]
    pub fn list_sessions_sql(&self) -> String {
        format!(
            "SELECT session_id FROM {} ORDER BY session_id ASC",
            self.qualified_table
        )
    }
}

/// 可插拔 PostgreSQL 参数化 SQL 执行接缝（供生产驱动如 `tokio-postgres`/`sqlx` 或合约测试注入）。
pub trait PostgresQueryExecutor: Send + Sync {
    fn query_optional_text(&self, sql: &str, params: &[SqlParam]) -> Result<Option<String>, String>;
    fn query_text_column(&self, sql: &str, params: &[SqlParam]) -> Result<Vec<String>, String>;
    fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String>;

    /// 在单个数据库事务内执行多条语句，闭包返回 `Err` 时自动回滚。
    ///
    /// 默认实现通过 `BEGIN` / `COMMIT` / `ROLLBACK` 驱动；真实连接池驱动（`tokio-postgres`/`sqlx`）
    /// 或内存测试执行器可覆写以在同一连接/锁作用域内保证严格 ACID 语义。
    fn with_transaction(
        &self,
        f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
    ) -> Result<(), String>
    where
        Self: Sized,
    {
        self.execute("BEGIN", &[])?;
        match f(self) {
            Ok(()) => {
                self.execute("COMMIT", &[])?;
                Ok(())
            }
            Err(err) => {
                let _ = self.execute("ROLLBACK", &[]);
                Err(err)
            }
        }
    }

    /// 供 `dyn PostgresQueryExecutor` 对象安全调用的事务入口。
    fn run_in_transaction(
        &self,
        f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
    ) -> Result<(), String> {
        struct RefExecutor<'a, T: ?Sized>(&'a T);
        impl<T: PostgresQueryExecutor + ?Sized> PostgresQueryExecutor for RefExecutor<'_, T> {
            fn query_optional_text(
                &self,
                sql: &str,
                params: &[SqlParam],
            ) -> Result<Option<String>, String> {
                self.0.query_optional_text(sql, params)
            }
            fn query_text_column(
                &self,
                sql: &str,
                params: &[SqlParam],
            ) -> Result<Vec<String>, String> {
                self.0.query_text_column(sql, params)
            }
            fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String> {
                self.0.execute(sql, params)
            }
            fn run_in_transaction(
                &self,
                f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
            ) -> Result<(), String> {
                self.0.run_in_transaction(f)
            }
        }
        self.execute("BEGIN", &[])?;
        let tx = RefExecutor(self);
        match f(&tx) {
            Ok(()) => {
                self.execute("COMMIT", &[])?;
                Ok(())
            }
            Err(err) => {
                let _ = self.execute("ROLLBACK", &[]);
                Err(err)
            }
        }
    }
}

/// 基于 `PostgresSqlContract` + `PostgresQueryExecutor` 的 `SessionSnapshotPort` 实现。
pub struct PostgresSessionSnapshotStore {
    config: PostgresConnectionConfig,
    contract: PostgresSqlContract,
    executor: Arc<dyn PostgresQueryExecutor>,
}

impl fmt::Debug for PostgresSessionSnapshotStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresSessionSnapshotStore")
            .field("config", &self.config)
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

impl PostgresSessionSnapshotStore {
    pub fn new(
        config: PostgresConnectionConfig,
        executor: Arc<dyn PostgresQueryExecutor>,
    ) -> Result<Self, String> {
        let contract = PostgresSqlContract::from_config(&config)?;
        Ok(Self {
            config,
            contract,
            executor,
        })
    }

    /// 执行幂等建表 DDL。
    pub fn ensure_schema(&self) -> Result<(), String> {
        let _ = self
            .executor
            .execute(&self.contract.ddl_create_table_sql(), &[])?;
        Ok(())
    }

    #[must_use]
    pub fn contract(&self) -> &PostgresSqlContract {
        &self.contract
    }
}

fn validate_session_id(session_id: &str) -> Result<&str, String> {
    let key = session_id.trim();
    if key.is_empty() || key.len() > MAX_SESSION_ID_LEN {
        return Err(format!("session_id must be 1..={MAX_SESSION_ID_LEN} bytes"));
    }
    if key.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("session_id contains forbidden control characters".to_string());
    }
    Ok(key)
}

fn now_unix_ms_i64() -> i64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(ms).unwrap_or(i64::MAX)
}

impl SessionSnapshotPort for PostgresSessionSnapshotStore {
    fn load_snapshot_json(&self, session_id: &str) -> Result<Option<String>, String> {
        let key = validate_session_id(session_id)?;
        let sql = self.contract.select_snapshot_sql();
        let loaded = self
            .executor
            .query_optional_text(&sql, &[SqlParam::Text(key.to_string())])?;
        if let Some(ref payload) = loaded {
            if payload.len() > self.config.max_payload_bytes {
                return Err(format!(
                    "loaded snapshot payload ({} bytes) exceeds limit ({} bytes)",
                    payload.len(),
                    self.config.max_payload_bytes
                ));
            }
        }
        Ok(loaded)
    }

    fn save_snapshot_json(&self, session_id: &str, payload: &str) -> Result<(), String> {
        let key = validate_session_id(session_id)?;
        if payload.len() > self.config.max_payload_bytes {
            return Err(format!(
                "snapshot payload ({} bytes) exceeds limit ({} bytes)",
                payload.len(),
                self.config.max_payload_bytes
            ));
        }
        let sql = self.contract.upsert_snapshot_sql();
        let _ = self.executor.execute(
            &sql,
            &[
                SqlParam::Text(key.to_string()),
                SqlParam::Text(payload.to_string()),
                SqlParam::BigInt(now_unix_ms_i64()),
            ],
        )?;
        Ok(())
    }

    fn delete_snapshot(&self, session_id: &str) -> Result<bool, String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Ok(false);
        }
        let key = validate_session_id(key)?;
        let sql = self.contract.delete_snapshot_sql();
        let affected = self
            .executor
            .execute(&sql, &[SqlParam::Text(key.to_string())])?;
        Ok(affected > 0)
    }

    fn list_session_ids(&self) -> Result<Vec<String>, String> {
        let sql = self.contract.list_sessions_sql();
        self.executor.query_text_column(&sql, &[])
    }
}

/// 组合远端 `StoragePort`：将 `BlobPort`（如 `S3CompatibleBlobStore`）与 `PostgresSessionSnapshotStore`
/// 统一装配为标准 `StoragePort`，上层控制面无需修改业务代码即可切换。
pub struct PostgresStoragePort {
    blobs: Arc<dyn BlobPort>,
    sessions: PostgresSessionSnapshotStore,
}

impl fmt::Debug for PostgresStoragePort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresStoragePort")
            .field("sessions", &self.sessions)
            .finish_non_exhaustive()
    }
}

impl PostgresStoragePort {
    pub fn new(
        config: PostgresConnectionConfig,
        executor: Arc<dyn PostgresQueryExecutor>,
        blobs: Arc<dyn BlobPort>,
    ) -> Result<Self, String> {
        let sessions = PostgresSessionSnapshotStore::new(config, executor)?;
        Ok(Self { blobs, sessions })
    }

    pub fn ensure_schema(&self) -> Result<(), String> {
        self.sessions.ensure_schema()
    }

    #[must_use]
    pub fn contract(&self) -> &PostgresSqlContract {
        self.sessions.contract()
    }
}

impl StoragePort for PostgresStoragePort {
    fn blobs(&self) -> &dyn BlobPort {
        self.blobs.as_ref()
    }

    fn sessions(&self) -> &dyn SessionSnapshotPort {
        &self.sessions
    }

    fn backend_kind(&self) -> &'static str {
        "postgres_remote"
    }
}

/// 合约验证用内存参数化 SQL 执行器（仅用于测试与契约校验，非真实 PostgreSQL 网络驱动）。
///
/// 严格核对 DDL、表名、参数个数与 `ON CONFLICT`/`ORDER BY` 模板；必须先通过 `ensure_schema()` 建表后才允许读写。
#[derive(Debug, Default)]
pub struct InMemoryPostgresExecutor {
    schema_ready: Mutex<bool>,
    rows: Mutex<BTreeMap<String, String>>,
    executed_sql: Mutex<Vec<String>>,
}

impl InMemoryPostgresExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn executed_sql_log(&self) -> Vec<String> {
        self.executed_sql
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn ensure_table_initialized(&self) -> Result<(), String> {
        let ready = *self
            .schema_ready
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !ready {
            return Err("schema not initialized: call ensure_schema() before queries".to_string());
        }
        Ok(())
    }
}

impl PostgresQueryExecutor for InMemoryPostgresExecutor {
    fn query_optional_text(&self, sql: &str, params: &[SqlParam]) -> Result<Option<String>, String> {
        self.executed_sql
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        self.ensure_table_initialized()?;
        if !sql.starts_with("SELECT payload_json FROM \"")
            || !sql.ends_with("\" WHERE session_id = $1")
            || params.len() != 1
        {
            return Err(format!("unexpected SELECT SQL contract: {sql}"));
        }
        let Some(SqlParam::Text(id)) = params.first() else {
            return Err("missing $1 Text session_id param".to_string());
        };
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(rows.get(id).cloned())
    }

    fn query_text_column(&self, sql: &str, params: &[SqlParam]) -> Result<Vec<String>, String> {
        self.executed_sql
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        self.ensure_table_initialized()?;
        if !sql.starts_with("SELECT session_id FROM \"")
            || !sql.ends_with("\" ORDER BY session_id ASC")
            || !params.is_empty()
        {
            return Err(format!("unexpected LIST SQL contract: {sql}"));
        }
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(rows.keys().cloned().collect())
    }

    fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String> {
        self.executed_sql
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        if sql.starts_with("CREATE TABLE IF NOT EXISTS \"")
            && sql.contains("session_id TEXT PRIMARY KEY")
            && params.is_empty()
        {
            *self
                .schema_ready
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = true;
            return Ok(0);
        }
        self.ensure_table_initialized()?;
        if sql.starts_with("INSERT INTO \"")
            && sql.contains("VALUES ($1, $2, $3)")
            && sql.contains("ON CONFLICT (session_id) DO UPDATE")
            && params.len() == 3
        {
            let (Some(SqlParam::Text(id)), Some(SqlParam::Text(payload)), Some(SqlParam::BigInt(_))) =
                (params.first(), params.get(1), params.get(2))
            else {
                return Err("missing ($1, $2, $3) UPSERT params".to_string());
            };
            let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            rows.insert(id.clone(), payload.clone());
            return Ok(1);
        }
        if sql.starts_with("DELETE FROM \"")
            && sql.ends_with("\" WHERE session_id = $1")
            && params.len() == 1
        {
            let Some(SqlParam::Text(id)) = params.first() else {
                return Err("missing $1 Text session_id param for DELETE".to_string());
            };
            let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            return Ok(u64::from(rows.remove(id).is_some()));
        }
        Err(format!("unexpected execute SQL contract: {sql}"))
    }
}

//! P3-B / Step 3：可插拔远端存储适配层（Cargo feature `remote-storage`，默认关闭）。
//!
//! - `s3_blob`：S3/MinIO 兼容对象存储 `S3CompatibleBlobStore`（实现 `BlobPort`）；
//! - `postgres`：PostgreSQL 参数化 SQL 契约与可插拔后端接缝 `PostgresStoragePort`；
//! - `postgres_session`：多租户 PostgreSQL `SessionBackend` 适配层 `PostgresSessionBackend`；
//! - `redis`：多租户 Redis `SessionBackend` 适配层 `RedisSessionBackend` 与纯 `std` RESP2 执行器。

pub mod postgres;
pub mod postgres_session;
pub mod redis;
pub mod s3_blob;

pub use postgres::{
    InMemoryPostgresExecutor, PostgresConnectionConfig, PostgresQueryExecutor,
    PostgresSessionSnapshotStore, PostgresSqlContract, PostgresStoragePort, SqlParam,
};
pub use postgres_session::{PostgresBackendConfig, PostgresSessionBackend};
pub use redis::{
    decode_resp_frame, encode_resp_command, redact_redis_url, InMemoryRedisExecutor,
    RedisBackendConfig, RedisCommandExecutor, RedisSessionBackend, RespValue, TcpRespExecutor,
};
pub use s3_blob::{validate_s3_endpoint, S3CompatibleBlobStore, S3CompatibleConfig};

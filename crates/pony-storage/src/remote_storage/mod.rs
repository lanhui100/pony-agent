//! P3-B：可插拔远端存储适配层（Cargo feature `remote-storage`，默认关闭）。
//!
//! - `s3_blob`：S3/MinIO 兼容对象存储 `S3CompatibleBlobStore`（实现 `BlobPort`）；
//! - `postgres`：PostgreSQL 参数化 SQL 契约与可插拔后端接缝 `PostgresStoragePort`（实现 `SessionSnapshotPort` / `StoragePort`）。

pub mod postgres;
pub mod s3_blob;

pub use postgres::{
    InMemoryPostgresExecutor, PostgresConnectionConfig, PostgresQueryExecutor,
    PostgresSessionSnapshotStore, PostgresSqlContract, PostgresStoragePort, SqlParam,
};
pub use s3_blob::{validate_s3_endpoint, S3CompatibleBlobStore, S3CompatibleConfig};

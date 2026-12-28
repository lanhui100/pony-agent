//! 跨实例工作流取消信号协调器（[`CancellationCoordinator`]）。
//!
//! - 默认提供纯内存 [`InMemoryCancellationCoordinator`]（单机/单测零额外依赖）；
//! - 启用 `remote-storage` feature 后提供基于 `pony-storage` `RedisCommandExecutor` 的
//!   [`RedisCancellationCoordinator`]（兼容 `TcpRespExecutor` 直连 Redis/Valkey 与 `InMemoryRedisExecutor` 离线验证），
//!   支持多副本间毫秒级取消信号传播。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::CheckpointStoreError;

/// 默认 Redis 取消键过期时间（秒），防止孤儿取消键无限累积。
pub const DEFAULT_CANCEL_TTL_SECONDS: u64 = 3_600;
/// 取消原因最大字节长度（防止超大载荷写入 Redis/事件日志）。
pub const MAX_CANCEL_REASON_BYTES: usize = 512;

/// 跨实例工作流取消协调契约。
pub trait CancellationCoordinator: Send + Sync + fmt::Debug {
    /// 写入指定 `run_id` 的取消信号与原因。
    fn request_cancel(&self, run_id: &str, reason: &str) -> Result<(), CheckpointStoreError>;

    /// 查询指定 `run_id` 是否已收到取消信号；若已取消返回 `Ok(Some(reason))`。
    fn is_cancelled(&self, run_id: &str) -> Result<Option<String>, CheckpointStoreError>;

    /// 清理指定 `run_id` 的取消信号（幂等）。
    fn clear_cancel(&self, run_id: &str) -> Result<(), CheckpointStoreError>;

    /// 可选的进程内即时取消通知器（用于免轮询唤醒执行中的节点；远端协调器默认返回 `None` 走定时轮询）。
    fn cancel_notifier(&self, _run_id: &str) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
}

/// 进程内线程安全取消协调器（默认实现，零外部依赖，支持 `tokio::sync::Notify` 免轮询即时唤醒）。
#[derive(Debug, Default, Clone)]
pub struct InMemoryCancellationCoordinator {
    cancelled: Arc<Mutex<HashMap<String, String>>>,
    notifiers: Arc<Mutex<HashMap<String, Arc<tokio::sync::Notify>>>>,
}

impl InMemoryCancellationCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl CancellationCoordinator for InMemoryCancellationCoordinator {
    fn request_cancel(&self, run_id: &str, reason: &str) -> Result<(), CheckpointStoreError> {
        validate_run_id_for_cancel(run_id)?;
        {
            let mut guard = self
                .cancelled
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.insert(run_id.to_string(), sanitize_cancel_reason(reason));
        }
        let notifier = self
            .notifiers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(run_id)
            .cloned();
        if let Some(notify) = notifier {
            notify.notify_waiters();
        }
        Ok(())
    }

    fn is_cancelled(&self, run_id: &str) -> Result<Option<String>, CheckpointStoreError> {
        validate_run_id_for_cancel(run_id)?;
        let guard = self
            .cancelled
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(guard.get(run_id).cloned())
    }

    fn clear_cancel(&self, run_id: &str) -> Result<(), CheckpointStoreError> {
        validate_run_id_for_cancel(run_id)?;
        self.cancelled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id);
        self.notifiers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id);
        Ok(())
    }

    fn cancel_notifier(&self, run_id: &str) -> Option<Arc<tokio::sync::Notify>> {
        let mut guard = self
            .notifiers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some(
            guard
                .entry(run_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                .clone(),
        )
    }
}

pub(crate) fn sanitize_cancel_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return "cancelled".to_string();
    }
    if trimmed.len() <= MAX_CANCEL_REASON_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_CANCEL_REASON_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn validate_run_id_for_cancel(run_id: &str) -> Result<(), CheckpointStoreError> {
    if run_id.is_empty()
        || run_id.len() > 256
        || run_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(CheckpointStoreError::InvalidRunId {
            run_id: run_id.to_string(),
            reason: "run_id must be 1..=256 non-whitespace printable characters".to_string(),
        });
    }
    Ok(())
}

#[cfg(feature = "remote-storage")]
mod redis_coordinator {
    use super::*;
    use pony_storage::remote_storage::{RedisCommandExecutor, RespValue};

    /// 基于 `pony-storage` [`RedisCommandExecutor`] 的分布式工作流取消协调器。
    ///
    /// 键格式：`{key_prefix}:wf:cancel:{run_id}`，通过 `SET ... EX` 写入取消原因、`GET` 轮询、`DEL` 清理。
    #[derive(Clone)]
    pub struct RedisCancellationCoordinator {
        key_prefix: String,
        ttl_seconds: u64,
        executor: Arc<dyn RedisCommandExecutor>,
    }

    impl fmt::Debug for RedisCancellationCoordinator {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RedisCancellationCoordinator")
                .field("key_prefix", &self.key_prefix)
                .field("ttl_seconds", &self.ttl_seconds)
                .finish_non_exhaustive()
        }
    }

    impl RedisCancellationCoordinator {
        pub fn new(
            key_prefix: impl Into<String>,
            executor: Arc<dyn RedisCommandExecutor>,
        ) -> Result<Self, CheckpointStoreError> {
            let key_prefix = key_prefix.into();
            if key_prefix.trim().is_empty()
                || key_prefix.contains(':')
                || key_prefix
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                return Err(CheckpointStoreError::Io {
                    reason: "redis key_prefix must be non-empty and must not contain `:` or whitespace"
                        .to_string(),
                });
            }
            Ok(Self {
                key_prefix,
                ttl_seconds: DEFAULT_CANCEL_TTL_SECONDS,
                executor,
            })
        }

        #[must_use]
        pub fn with_ttl_seconds(mut self, ttl_seconds: u64) -> Self {
            self.ttl_seconds = ttl_seconds.max(1);
            self
        }

        fn cancel_key(&self, run_id: &str) -> Result<String, CheckpointStoreError> {
            validate_run_id_for_cancel(run_id)?;
            Ok(format!("{}:wf:cancel:{run_id}", self.key_prefix))
        }
    }

    impl CancellationCoordinator for RedisCancellationCoordinator {
        fn request_cancel(&self, run_id: &str, reason: &str) -> Result<(), CheckpointStoreError> {
            let key = self.cancel_key(run_id)?;
            let value = sanitize_cancel_reason(reason);
            let ttl = self.ttl_seconds.max(1).to_string();
            let res = self
                .executor
                .execute_command(&["SET", &key, &value, "EX", &ttl]);
            res.map(|_| ()).map_err(|reason| CheckpointStoreError::Io {
                reason: format!("redis request_cancel failed: {reason}"),
            })
        }

        fn is_cancelled(&self, run_id: &str) -> Result<Option<String>, CheckpointStoreError> {
            let key = self.cancel_key(run_id)?;
            let resp = self
                .executor
                .execute_command(&["GET", &key])
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("redis is_cancelled failed: {reason}"),
                })?;
            match resp {
                RespValue::Null => Ok(None),
                RespValue::BulkString(bytes) => {
                    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                }
                RespValue::SimpleString(s) => Ok(Some(s)),
                other => Err(CheckpointStoreError::Io {
                    reason: format!("unexpected Redis GET reply for cancel key: {other:?}"),
                }),
            }
        }

        fn clear_cancel(&self, run_id: &str) -> Result<(), CheckpointStoreError> {
            let key = self.cancel_key(run_id)?;
            self.executor
                .execute_command(&["DEL", &key])
                .map(|_| ())
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("redis clear_cancel failed: {reason}"),
                })
        }
    }
}

#[cfg(feature = "remote-storage")]
pub use redis_coordinator::RedisCancellationCoordinator;

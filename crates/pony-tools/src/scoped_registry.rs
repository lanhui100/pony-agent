//! 租户/会话级工具作用域注册表 [`ScopedToolRegistry`] 与读写并发栅栏 [`ToolConcurrencyBarrier`]。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::outcome::ToolOutcomeEnvelope;

/// 工具并发执行模式：只读工具可并行（共享读锁），写/副作用工具独占串行（排他写锁）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolConcurrencyMode {
    ConcurrentRead,
    ExclusiveWrite,
}

impl ToolConcurrencyMode {
    /// 基于内建只读白名单推断并发模式；未知或外部工具 fail-closed 为 `ExclusiveWrite`。
    #[must_use]
    pub fn from_tool_name(name: &str) -> Self {
        if crate::tools::tool_is_concurrent_safe(name) {
            Self::ConcurrentRead
        } else {
            Self::ExclusiveWrite
        }
    }
}

/// 不可变作用域策略（租户/会话/Recipe 级可见性与鉴权规则，denylist 永远优先于 allowlist）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolScopePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist: Option<BTreeSet<String>>,
    #[serde(default)]
    pub denylist: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl ToolScopePolicy {
    #[must_use]
    pub fn is_allowed(&self, tool_name: &str) -> bool {
        if self.denylist.contains(tool_name) {
            return false;
        }
        match &self.allowlist {
            Some(allow) => allow.contains(tool_name),
            None => true,
        }
    }
}

/// 工具目录条目描述。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScopedToolEntry {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub concurrency_mode: ToolConcurrencyMode,
}

/// 共享只读底层工具目录抽象。
pub trait ToolCatalog: Send + Sync + fmt::Debug {
    fn list_entries(&self) -> Vec<ScopedToolEntry>;
    fn find_entry(&self, name: &str) -> Option<ScopedToolEntry>;
}

/// 内存只读工具目录（供微内核组装与集成测试使用）。
#[derive(Debug, Clone, Default)]
pub struct InMemoryToolCatalog {
    entries: BTreeMap<String, ScopedToolEntry>,
}

impl InMemoryToolCatalog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, entry: ScopedToolEntry) -> &mut Self {
        self.entries.insert(entry.name.clone(), entry);
        self
    }
}

impl ToolCatalog for InMemoryToolCatalog {
    fn list_entries(&self) -> Vec<ScopedToolEntry> {
        self.entries.values().cloned().collect()
    }

    fn find_entry(&self, name: &str) -> Option<ScopedToolEntry> {
        self.entries.get(name).cloned()
    }
}

/// 会话/作用域级异步读写并发栅栏：多读并行，单写排他。
#[derive(Clone, Default)]
pub struct ToolConcurrencyBarrier {
    lock: Arc<RwLock<()>>,
}

impl fmt::Debug for ToolConcurrencyBarrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolConcurrencyBarrier")
            .finish_non_exhaustive()
    }
}

impl ToolConcurrencyBarrier {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn run<F, Fut>(&self, mode: ToolConcurrencyMode, op: F) -> ToolOutcomeEnvelope
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ToolOutcomeEnvelope>,
    {
        match mode {
            ToolConcurrencyMode::ConcurrentRead => {
                let _guard = self.lock.read().await;
                op().await
            }
            ToolConcurrencyMode::ExclusiveWrite => {
                let _guard = self.lock.write().await;
                op().await
            }
        }
    }
}

/// 作用域工具注册表视图：不克隆、不修改全局目录，按策略过滤可见工具并在调用时自动套用并发栅栏与遥测。
#[derive(Clone, Debug)]
pub struct ScopedToolRegistry {
    base: Arc<dyn ToolCatalog>,
    policy: Arc<ToolScopePolicy>,
    barrier: ToolConcurrencyBarrier,
}

impl ScopedToolRegistry {
    #[must_use]
    pub fn new(base: Arc<dyn ToolCatalog>, policy: ToolScopePolicy) -> Self {
        Self {
            base,
            policy: Arc::new(policy),
            barrier: ToolConcurrencyBarrier::new(),
        }
    }

    #[must_use]
    pub fn with_barrier(
        base: Arc<dyn ToolCatalog>,
        policy: ToolScopePolicy,
        barrier: ToolConcurrencyBarrier,
    ) -> Self {
        Self {
            base,
            policy: Arc::new(policy),
            barrier,
        }
    }

    #[must_use]
    pub fn policy(&self) -> &ToolScopePolicy {
        &self.policy
    }

    #[must_use]
    pub fn visible_tools(&self) -> Vec<ScopedToolEntry> {
        self.base
            .list_entries()
            .into_iter()
            .filter(|entry| self.policy.is_allowed(&entry.name))
            .collect()
    }

    pub fn authorize(&self, tool_name: &str) -> Result<ScopedToolEntry, (&'static str, String)> {
        if !self.policy.is_allowed(tool_name) {
            return Err((
                "tool_not_authorized",
                format!("tool `{tool_name}` is denied by scope policy"),
            ));
        }
        self.base.find_entry(tool_name).ok_or_else(|| {
            (
                "tool_not_found",
                format!("tool `{tool_name}` does not exist in catalog"),
            )
        })
    }

    /// 鉴权 + 按工具并发模式套用读写栅栏 + 填充耗时/作用域/并发模式遥测。
    pub async fn execute_with<F, Fut>(&self, tool_name: &str, op: F) -> ToolOutcomeEnvelope
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ToolOutcomeEnvelope>,
    {
        let entry = match self.authorize(tool_name) {
            Ok(e) => e,
            Err((code, msg)) => {
                return ToolOutcomeEnvelope::error(tool_name, code, msg)
                    .with_scope(self.policy.tenant_id.clone(), self.policy.session_id.clone());
            }
        };

        let started = Instant::now();
        let mode = entry.concurrency_mode;
        let outcome = self.barrier.run(mode, op).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        outcome
            .with_duration_ms(duration_ms)
            .with_scope(self.policy.tenant_id.clone(), self.policy.session_id.clone())
            .with_concurrency_mode(mode)
    }
}

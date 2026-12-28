//! `pony-http` 共享路由器状态与 `TurnHandler` 业务宿主抽象。

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use pony_workflow::WorkflowEngine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::HttpError;
use crate::principal::Principal;

pub const DEFAULT_WORKFLOW_ID: &str = "default";
pub const META_TENANT_ID: &str = "_pony_tenant_id";
pub const META_SUBJECT: &str = "_pony_subject";

/// 向后兼容 `pony-cli` `StartTurnBody` 的扩展 Turn 请求体（`camelCase`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnRequest {
    pub message: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

/// `POST /v1/turns` 响应体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTurnResponse {
    pub turn_id: String,
    pub session_id: String,
    pub tenant_id: String,
    pub reply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

pub type TurnFuture<'a> =
    Pin<Box<dyn Future<Output = Result<StartTurnResponse, HttpError>> + Send + 'a>>;

/// 供宿主接入 `AgentRuntime` / 业务调度器的异步 Turn 执行接缝。
pub trait TurnHandler: Send + Sync {
    fn handle_turn<'a>(
        &'a self,
        principal: &'a Principal,
        request: StartTurnRequest,
    ) -> TurnFuture<'a>;
}

/// 可挂载 `pony-http` 路由器的共享状态。
#[derive(Clone)]
pub struct PonyHttpState {
    turn_handler: Option<Arc<dyn TurnHandler>>,
    workflows: Arc<RwLock<BTreeMap<String, Arc<WorkflowEngine>>>>,
    run_owners: Arc<RwLock<BTreeMap<(String, String), String>>>,
    service_name: String,
    version: String,
}

impl fmt::Debug for PonyHttpState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PonyHttpState")
            .field("service_name", &self.service_name)
            .field("version", &self.version)
            .field("has_turn_handler", &self.turn_handler.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for PonyHttpState {
    fn default() -> Self {
        Self::new()
    }
}

impl PonyHttpState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            turn_handler: None,
            workflows: Arc::new(RwLock::new(BTreeMap::new())),
            run_owners: Arc::new(RwLock::new(BTreeMap::new())),
            service_name: "pony-http".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    #[must_use]
    pub fn with_service_info(
        mut self,
        service_name: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        self.service_name = service_name.into();
        self.version = version.into();
        self
    }

    #[must_use]
    pub fn with_turn_handler(mut self, handler: Arc<dyn TurnHandler>) -> Self {
        self.turn_handler = Some(handler);
        self
    }

    #[must_use]
    pub fn with_workflow_engine(
        self,
        workflow_id: impl Into<String>,
        engine: Arc<WorkflowEngine>,
    ) -> Self {
        let mut guard = self.workflows.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(workflow_id.into(), engine);
        drop(guard);
        self
    }

    pub fn register_workflow_engine(
        &self,
        workflow_id: impl Into<String>,
        engine: Arc<WorkflowEngine>,
    ) {
        let mut guard = self.workflows.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(workflow_id.into(), engine);
    }

    #[must_use]
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    #[must_use]
    pub fn turn_handler(&self) -> Option<&Arc<dyn TurnHandler>> {
        self.turn_handler.as_ref()
    }

    #[must_use]
    pub fn workflow_engine(&self, workflow_id: &str) -> Option<Arc<WorkflowEngine>> {
        let guard = self.workflows.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(workflow_id).cloned()
    }

    #[must_use]
    pub fn workflow_ids(&self) -> Vec<String> {
        let guard = self.workflows.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.keys().cloned().collect()
    }

    /// 原子预占 `(workflow_id, run_id)` 归属权，防止并发 TOCTOU 竞态。
    /// 若已存在归属，返回 `Err(existing_owner)`。
    pub fn try_reserve_run_owner(
        &self,
        workflow_id: &str,
        run_id: &str,
        tenant_id: &str,
    ) -> Result<(), String> {
        let mut guard = self.run_owners.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (workflow_id.to_string(), run_id.to_string());
        if let Some(existing) = guard.get(&key) {
            return Err(existing.clone());
        }
        guard.insert(key, tenant_id.to_string());
        Ok(())
    }

    /// 当 `engine.start` 失败时释放预占的归属权，防止幽灵缓存污染。
    pub fn release_run_owner(&self, workflow_id: &str, run_id: &str) {
        let mut guard = self.run_owners.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&(workflow_id.to_string(), run_id.to_string()));
    }

    #[must_use]
    pub fn cached_run_owner(&self, workflow_id: &str, run_id: &str) -> Option<String> {
        let guard = self.run_owners.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(&(workflow_id.to_string(), run_id.to_string()))
            .cloned()
    }
}

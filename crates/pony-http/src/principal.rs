//! 认证主体（[`Principal`]）与 Axum Extractor / Tower Middleware。
//!
//! `pony-http` 不内置任何特定业务鉴权系统（JWT/OAuth/Session），而是约定由宿主应用
//! 的认证中间件将 [`Principal`] 注入 `http::Request::extensions()`，所有受保护端点
//! 通过 [`AuthenticatedPrincipal`] 提取器严格校验（缺失即返回 `401 Unauthorized`）。

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::extract::FromRequestParts;
use http::request::Parts;
use http::Request;
use serde::{Deserialize, Serialize};
use tower_layer::Layer;
use tower_service::Service;

use crate::error::HttpError;

pub const HEADER_TENANT_ID: &str = "x-pony-tenant-id";
pub const HEADER_SUBJECT: &str = "x-pony-subject";
pub const HEADER_SCOPES: &str = "x-pony-scopes";

/// 经宿主认证中间件注入的请求主体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Principal {
    pub tenant_id: String,
    pub subject: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

impl Principal {
    #[must_use]
    pub fn new(tenant_id: impl Into<String>, subject: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            subject: subject.into(),
            scopes: Vec::new(),
            attributes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scopes.push(scope.into());
        self
    }

    #[must_use]
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope || s == "*")
    }
}

/// Axum 请求提取器：要求 `Extensions` 中存在合法的非空 [`Principal`]。
#[derive(Debug, Clone)]
pub struct AuthenticatedPrincipal(pub Principal);

impl<S> FromRequestParts<S> for AuthenticatedPrincipal
where
    S: Send + Sync,
{
    type Rejection = HttpError;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let extracted = parts.extensions.get::<Principal>().cloned();
        async move {
            let Some(principal) = extracted else {
                return Err(HttpError::Unauthorized(
                    "missing Principal in request extensions".to_string(),
                ));
            };
            if principal.tenant_id.trim().is_empty() || principal.subject.trim().is_empty() {
                return Err(HttpError::Unauthorized(
                    "Principal tenant_id and subject must be non-empty".to_string(),
                ));
            }
            Ok(Self(principal))
        }
    }
}

/// 静态主体注入 Layer（用于本地开发、单租户托管或嵌入式 CLI 宿主）。
#[derive(Debug, Clone)]
pub struct StaticPrincipalLayer {
    principal: Principal,
}

impl StaticPrincipalLayer {
    #[must_use]
    pub fn new(principal: Principal) -> Self {
        Self { principal }
    }
}

impl<S> Layer<S> for StaticPrincipalLayer {
    type Service = StaticPrincipalService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        StaticPrincipalService {
            inner,
            principal: self.principal.clone(),
        }
    }
}

/// [`StaticPrincipalLayer`] 对应的 Tower Service。
#[derive(Debug, Clone)]
pub struct StaticPrincipalService<S> {
    inner: S,
    principal: Principal,
}

impl<S, B> Service<Request<B>> for StaticPrincipalService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        if req.extensions().get::<Principal>().is_none() {
            req.extensions_mut().insert(self.principal.clone());
        }
        self.inner.call(req)
    }
}

/// 可信反代 Header 主体提取 Layer（读取 `X-Pony-Tenant-Id` / `X-Pony-Subject` / `X-Pony-Scopes`）。
///
/// 若请求未携带合法 Header，则不注入 `Principal`，交由 [`AuthenticatedPrincipal`] 严格返回 `401`。
#[derive(Debug, Clone, Default)]
pub struct PrincipalHeaderLayer;

impl PrincipalHeaderLayer {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl<S> Layer<S> for PrincipalHeaderLayer {
    type Service = PrincipalHeaderService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PrincipalHeaderService { inner }
    }
}

/// [`PrincipalHeaderLayer`] 对应的 Tower Service。
#[derive(Debug, Clone)]
pub struct PrincipalHeaderService<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for PrincipalHeaderService<S>
where
    S: Service<Request<B>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        if req.extensions().get::<Principal>().is_none() {
            let tenant = req
                .headers()
                .get(HEADER_TENANT_ID)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let subject = req
                .headers()
                .get(HEADER_SUBJECT)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            if let (Some(tenant_id), Some(subject)) = (tenant, subject) {
                let scopes = req
                    .headers()
                    .get(HEADER_SCOPES)
                    .and_then(|v| v.to_str().ok())
                    .map(|raw| {
                        raw.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                req.extensions_mut().insert(Principal {
                    tenant_id,
                    subject,
                    scopes,
                    attributes: BTreeMap::new(),
                });
            }
        }
        let fut = self.inner.call(req);
        Box::pin(fut)
    }
}

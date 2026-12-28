//! `pony-http` 统一 HTTP 错误模型与 `WorkflowError` 状态码映射。

use axum::response::{IntoResponse, Response};
use axum::Json;
use http::StatusCode;
use pony_workflow::{CheckpointStoreError, WorkflowError};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Unauthorized(String),
    Forbidden(String),
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    UnprocessableEntity(String),
    ServiceUnavailable(String),
    Internal(String),
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

impl HttpError {
    #[must_use]
    pub fn status_and_code(&self) -> (StatusCode, &'static str, &str) {
        match self {
            Self::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, "unauthorized", msg),
            Self::Forbidden(msg) => (StatusCode::FORBIDDEN, "forbidden", msg),
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, "bad_request", msg),
            Self::NotFound(msg) => (StatusCode::NOT_FOUND, "not_found", msg),
            Self::Conflict(msg) => (StatusCode::CONFLICT, "conflict", msg),
            Self::UnprocessableEntity(msg) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "unprocessable_entity", msg)
            }
            Self::ServiceUnavailable(msg) => {
                (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", msg)
            }
            Self::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error", msg),
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let (status, code, message) = self.status_and_code();
        let body = ErrorEnvelope {
            error: ErrorBody { code, message },
        };
        (status, Json(body)).into_response()
    }
}

impl From<WorkflowError> for HttpError {
    fn from(err: WorkflowError) -> Self {
        match err {
            WorkflowError::RunNotFound { .. } | WorkflowError::NodeNotFound { .. } => {
                Self::NotFound(err.to_string())
            }
            WorkflowError::RunNotSuspended { .. }
            | WorkflowError::InvalidResumeToken { .. }
            | WorkflowError::Cancelled { .. }
            | WorkflowError::RunAlreadyTerminal { .. } => {
                Self::Conflict(err.to_string())
            }
            WorkflowError::HookDenied { .. } | WorkflowError::HookTerminated { .. } => Self::Forbidden(err.to_string()),
            WorkflowError::MaxStepsExceeded { .. } | WorkflowError::MaxDepthExceeded { .. } => {
                Self::UnprocessableEntity(err.to_string())
            }
            WorkflowError::Store(ref cp) => match cp {
                CheckpointStoreError::NotFound { .. } => Self::NotFound(err.to_string()),
                CheckpointStoreError::InvalidRunId { .. } => Self::BadRequest(err.to_string()),
                CheckpointStoreError::Locked { .. }
                | CheckpointStoreError::ResumeTokenMismatch { .. }
                | CheckpointStoreError::ResumeAlreadyConsumed { .. } => {
                    Self::Conflict(err.to_string())
                }
                CheckpointStoreError::Serialization { .. } | CheckpointStoreError::Io { .. } => {
                    Self::Internal(err.to_string())
                }
            },
            WorkflowError::DuplicateNode { .. }
            | WorkflowError::NodeFailed { .. }
            | WorkflowError::Hook(_) | WorkflowError::InvalidPatch { .. } => Self::Internal(err.to_string()),
        }
    }
}

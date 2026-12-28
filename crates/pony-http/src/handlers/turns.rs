//! `POST /v1/turns` 对话轮次执行端点。

use axum::extract::State;
use axum::Json;

use crate::error::HttpError;
use crate::principal::AuthenticatedPrincipal;
use crate::state::{PonyHttpState, StartTurnRequest, StartTurnResponse};

pub async fn post_turn(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<StartTurnRequest>,
) -> Result<Json<StartTurnResponse>, HttpError> {
    if req.message.trim().is_empty() {
        return Err(HttpError::BadRequest("message cannot be empty".to_string()));
    }
    let Some(handler) = state.turn_handler() else {
        return Err(HttpError::ServiceUnavailable(
            "turn handler is not configured on this router".to_string(),
        ));
    };
    let response = handler.handle_turn(&principal, req).await?;
    Ok(Json(response))
}

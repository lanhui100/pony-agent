//! Remote HTTP Hook 执行器（POST JSON `HookEvent` → `HookDecision`）。

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use pony_protocol::unified_hooks::{
    HookDecision, HookError, HookEvent, HookExecutor, HookFuture, HookPoint, HookTransport,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

const MAX_REMOTE_HOOK_TIMEOUT_MS: u64 = 300_000;
const MAX_REMOTE_HOOK_BODY_BYTES: usize = 2 * 1024 * 1024; // 2 MiB

/// 通过 HTTP POST 调用远端业务 Hook 服务的执行器。
pub struct RemoteHttpHookExecutor {
    id: String,
    points: Vec<HookPoint>,
    endpoint: String,
    headers: HeaderMap,
    timeout: Duration,
    transport: HookTransport,
    client: reqwest::Client,
}

impl fmt::Debug for RemoteHttpHookExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHttpHookExecutor")
            .field("id", &self.id)
            .field("endpoint", &self.endpoint)
            .field("timeout_ms", &self.timeout.as_millis())
            .finish_non_exhaustive()
    }
}

impl RemoteHttpHookExecutor {
    pub fn new(
        id: impl Into<String>,
        points: Vec<HookPoint>,
        endpoint: impl Into<String>,
        raw_headers: BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Result<Self, HookError> {
        let endpoint = endpoint.into();
        let mut headers = HeaderMap::new();
        for (k, v) in raw_headers {
            if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
                return Err(HookError::non_retryable(
                    "hook_restricted_header",
                    format!("header `{k}` cannot be overridden in RemoteHttpHookExecutor"),
                ));
            }
            let header_name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
                HookError::non_retryable(
                    "hook_invalid_header",
                    format!("invalid hook header name `{k}`: {err}"),
                )
            })?;
            let header_val = HeaderValue::from_str(&v).map_err(|err| {
                HookError::non_retryable(
                    "hook_invalid_header",
                    format!("invalid hook header value for `{k}`: {err}"),
                )
            })?;
            headers.insert(header_name, header_val);
        }
        let clamped_ms = timeout_ms.clamp(1, MAX_REMOTE_HOOK_TIMEOUT_MS);
        let timeout = Duration::from_millis(clamped_ms);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|err| {
                HookError::non_retryable(
                    "hook_http_client_init_failed",
                    format!("failed to build http client: {err}"),
                )
            })?;
        let transport = HookTransport::RemoteHttp {
            endpoint: endpoint.clone(),
            timeout_ms: clamped_ms,
            headers: BTreeMap::new(),
        };
        Ok(Self {
            id: id.into(),
            points,
            endpoint,
            headers,
            timeout,
            transport,
            client,
        })
    }
}

impl HookExecutor for RemoteHttpHookExecutor {
    fn id(&self) -> &str {
        &self.id
    }

    fn transport(&self) -> &HookTransport {
        &self.transport
    }

    fn supported_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>> {
        Box::pin(async move {
            let response = self
                .client
                .post(&self.endpoint)
                .headers(self.headers.clone())
                .json(event)
                .send()
                .await
                .map_err(|err| {
                    if err.is_timeout() {
                        HookError::retryable(
                            "hook_timeout",
                            format!(
                                "remote hook `{}` timed out after {}ms",
                                self.id,
                                self.timeout.as_millis()
                            ),
                        )
                    } else if err.is_builder() {
                        HookError::non_retryable(
                            "hook_http_invalid_request",
                            format!("remote hook `{}` invalid request: {err}", self.id),
                        )
                    } else {
                        HookError::retryable(
                            "hook_http_transport_error",
                            format!("remote hook `{}` request failed: {err}", self.id),
                        )
                    }
                })?;

            if let Some(len) = response.content_length() {
                if usize::try_from(len).unwrap_or(usize::MAX) > MAX_REMOTE_HOOK_BODY_BYTES {
                    return Err(HookError::non_retryable(
                        "hook_response_too_large",
                        format!(
                            "remote hook `{}` response exceeded {MAX_REMOTE_HOOK_BODY_BYTES} bytes",
                            self.id
                        ),
                    ));
                }
            }

            let status = response.status();
            let bytes = response.bytes().await.map_err(|err| {
                HookError::retryable(
                    "hook_http_body_read_failed",
                    format!("remote hook `{}` body read failed: {err}", self.id),
                )
            })?;
            if bytes.len() > MAX_REMOTE_HOOK_BODY_BYTES {
                return Err(HookError::non_retryable(
                    "hook_response_too_large",
                    format!(
                        "remote hook `{}` response exceeded {MAX_REMOTE_HOOK_BODY_BYTES} bytes",
                        self.id
                    ),
                ));
            }

            if !status.is_success() {
                let body = String::from_utf8_lossy(&bytes);
                let preview: String = body.chars().take(256).collect();
                let msg = format!(
                    "remote hook `{}` returned HTTP {}: {}",
                    self.id,
                    status.as_u16(),
                    preview
                );
                return if status.is_server_error() {
                    Err(HookError::retryable("hook_http_5xx", msg))
                } else {
                    Err(HookError::non_retryable("hook_http_4xx", msg))
                };
            }

            serde_json::from_slice::<HookDecision>(&bytes).map_err(|err| {
                HookError::non_retryable(
                    "hook_invalid_decision_json",
                    format!(
                        "remote hook `{}` returned invalid HookDecision JSON: {err}",
                        self.id
                    ),
                )
            })
        })
    }
}

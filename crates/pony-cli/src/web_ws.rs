//! Milestone 5 (`pony web`) RFC 6455 WebSocket 通道（`GET /v1/ws`）。
//!
//! 面向原生 App / 小程序等未来客户端，在同一条全双工 WebSocket 连接上多路复用：
//! - JSON-RPC 请求/响应（复用 `web_rpc::execute_rpc_for_ws`，保持与 HTTP 一致的 `AuthPrincipal` 权限隔离与路径守卫，支持并发无阻塞派发）；
//! - 会话事件流订阅/取消订阅（对接 `HostControlPlane::event_bus()`，支持 `minTier` 与 `lastEventId` 重放）；
//! - 控制面与事件面双通道优先级调度、协议级 Ping/Pong 存活检测、慢读超时防护、在途吊销即时断开以及优雅停机。

use crate::http_server::{
    error_response, internal_error_fallback, is_valid_identifier, ServerBody, ServerState,
};
use crate::web_auth::AuthPrincipal;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use bytes::{Bytes, BytesMut};
use http::header::{self, HeaderMap, HeaderValue};
use http::{Request, Response, StatusCode, Version};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use pony_agent_core::agent::sse_adapter::{parse_attention_tier, tier_meets_min, SseEventEnvelope};
use pony_protocol::attention::EventAttentionTier;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

/// RFC 6455 §1.3 握手魔数。
pub const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// 默认最大并发 WebSocket 连接数。
pub const DEFAULT_MAX_WS_CLIENTS: usize = 128;
/// 单条 WebSocket 连接最多同时订阅的会话数。
pub const MAX_WS_SUBSCRIPTIONS_PER_CONN: usize = 16;
/// 单条 WebSocket 连接最多并发在途 RPC 数（防任务风暴与队头阻塞）。
pub const MAX_WS_CONCURRENT_RPCS: usize = 8;
/// 单帧与重组后消息的最大负载（1 MiB）。
pub const MAX_WS_MESSAGE_BYTES: usize = 1_048_576;
/// 控制帧/RPC 响应优先通道容量。
pub const WS_CTRL_QUEUE_CAPACITY: usize = 64;
/// 订阅事件通道容量（慢消费者降级丢弃并上报 `stream_lagged`，不阻塞控制面）。
pub const WS_OUTBOUND_QUEUE_CAPACITY: usize = 128;
/// 停机时发送关闭帧的最大共享超时。
pub const WS_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// 单帧半包补齐读超时（防 Slowloris 占满连接槽位）。
pub const WS_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 控制面回写超时。
const WS_CTRL_SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// 单订阅去重窗口上限。
const WS_SEEN_IDS_CAP: usize = 256;

pub const CLOSE_NORMAL: u16 = 1000;
pub const CLOSE_GOING_AWAY: u16 = 1001;
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
pub const CLOSE_INVALID_UTF8: u16 = 1007;
pub const CLOSE_MESSAGE_TOO_BIG: u16 = 1009;
pub const CLOSE_SESSION_REVOKED: u16 = 4001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsOpcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl WsOpcode {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    const fn as_u8(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Text(Bytes),
    Binary(Bytes),
    Ping(Bytes),
    Pong(Bytes),
    Close { code: u16, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsDecodeError {
    UnexpectedEof,
    Io,
    ReadTimeout,
    ProtocolError(&'static str),
    MessageTooBig,
    InvalidUtf8,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsClientMessage {
    Rpc {
        id: String,
        command: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
    Subscribe {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default, rename = "minTier")]
        min_tier: Option<String>,
        #[serde(default, rename = "lastEventId")]
        last_event_id: Option<String>,
    },
    Unsubscribe {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    Ping {
        #[serde(default)]
        ts: Option<u64>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsServerMessage {
    Hello {
        version: &'static str,
        principal: String,
    },
    RpcResult {
        id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WsErrorBody>,
    },
    Subscribed {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "replayGap", skip_serializing_if = "std::ops::Not::not")]
        replay_gap: bool,
    },
    Unsubscribed {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    Event {
        #[serde(rename = "sessionId")]
        session_id: String,
        event: WsEventEnvelope,
    },
    StreamLagged {
        #[serde(rename = "sessionId")]
        session_id: String,
        skipped: u64,
    },
    Pong {
        #[serde(skip_serializing_if = "Option::is_none")]
        ts: Option<u64>,
    },
    Error {
        code: String,
        message: String,
    },
    Shutdown,
}

#[derive(Debug, Serialize)]
struct WsErrorBody {
    code: String,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WsEventEnvelope {
    session_id: String,
    event_name: String,
    event_id: String,
    attention_tier: EventAttentionTier,
    frame: String,
}

impl From<SseEventEnvelope> for WsEventEnvelope {
    fn from(e: SseEventEnvelope) -> Self {
        Self {
            session_id: e.session_id,
            event_name: e.event_name,
            event_id: e.event_id,
            attention_tier: e.attention_tier,
            frame: e.frame,
        }
    }
}

/// 根据 RFC 6455 §1.3 计算 `Sec-WebSocket-Accept`。
#[must_use]
pub fn compute_accept_key(sec_websocket_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(sec_websocket_key.trim().as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let digest = hasher.finalize();
    BASE64_STD.encode(digest)
}

/// 校验 RFC 6455 §4.2.1 升级请求头（含单值约束，拒绝重复关键头）。
#[expect(
    clippy::result_large_err,
    reason = "HTTP error Response<ServerBody> returned directly on invalid upgrade"
)]
pub(crate) fn validate_upgrade_headers(
    headers: &HeaderMap,
) -> Result<String, Response<ServerBody>> {
    if headers.get_all(header::UPGRADE).iter().count() != 1 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "Upgrade header must appear exactly once",
        ));
    }
    let upgrade_ok = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    if !upgrade_ok {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "missing or invalid Upgrade: websocket header",
        ));
    }

    let conn_ok = headers.get_all(header::CONNECTION).iter().any(|val| {
        val.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
    });
    if !conn_ok {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "missing Connection: upgrade header",
        ));
    }

    if headers.get_all("sec-websocket-version").iter().count() != 1 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "Sec-WebSocket-Version header must appear exactly once",
        ));
    }
    let version_ok = headers
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "13");
    if !version_ok {
        let mut resp = error_response(
            StatusCode::UPGRADE_REQUIRED,
            "unsupported_ws_version",
            "Sec-WebSocket-Version must be 13",
        );
        resp.headers_mut().insert(
            header::HeaderName::from_static("sec-websocket-version"),
            HeaderValue::from_static("13"),
        );
        return Err(resp);
    }

    if headers.get_all("sec-websocket-key").iter().count() != 1 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "Sec-WebSocket-Key header must appear exactly once",
        ));
    }
    let Some(key_raw) = headers
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "missing Sec-WebSocket-Key header",
        ));
    };
    let Ok(decoded) = BASE64_STD.decode(key_raw.as_bytes()) else {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "invalid base64 Sec-WebSocket-Key",
        ));
    };
    if decoded.len() != 16 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "Sec-WebSocket-Key must decode to 16 bytes",
        ));
    }
    Ok(key_raw.to_string())
}

/// 校验客户端 Close 帧负载（RFC 6455 §5.5.1 & §7.4.1）。
/// 返回 `Ok(reply_code)` 或 `Err(error_close_code)`。
pub fn validate_close_payload(payload: &[u8]) -> Result<u16, u16> {
    if payload.is_empty() {
        return Ok(CLOSE_NORMAL);
    }
    if payload.len() == 1 {
        return Err(CLOSE_PROTOCOL_ERROR);
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    let valid_code = matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999);
    if !valid_code {
        return Err(CLOSE_PROTOCOL_ERROR);
    }
    if std::str::from_utf8(&payload[2..]).is_err() {
        return Err(CLOSE_INVALID_UTF8);
    }
    Ok(CLOSE_NORMAL)
}

/// 处理已鉴权的 `GET /v1/ws` 升级请求，返回 `101 Switching Protocols` 并在后台启动帧循环。
pub(crate) fn handle_ws_upgrade(
    mut req: Request<Incoming>,
    principal: AuthPrincipal,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    if *state.shutdown_rx.borrow() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_shutting_down",
            "server is shutting down",
        );
    }

    if req.version() != Version::HTTP_11 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "bad_ws_upgrade",
            "WebSocket upgrade requires HTTP/1.1",
        );
    }

    let key = match validate_upgrade_headers(req.headers()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };

    let Ok(permit) = Arc::clone(&state.ws_semaphore).try_acquire_owned() else {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "ws_client_limit",
            "server reached maximum concurrent WebSocket connections",
        );
    };

    let accept = compute_accept_key(&key);
    let on_upgrade = hyper::upgrade::on(&mut req);
    let state_cloned = Arc::clone(state);
    tokio::spawn(async move {
        run_ws_connection(on_upgrade, principal, state_cloned, permit).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header("sec-websocket-accept", accept)
        .body(ServerBody::Static(None))
        .unwrap_or_else(|_| internal_error_fallback())
}

/// 读取一帧来自客户端的掩码 RFC 6455 帧；遇到干净 EOF 返回 `Ok(None)`。
pub async fn read_raw_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload: usize,
) -> Result<Option<(bool, WsOpcode, Bytes)>, WsDecodeError> {
    let mut header_bytes = [0u8; 2];
    match reader.read_exact(&mut header_bytes).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return Err(WsDecodeError::Io),
    }

    let fin = (header_bytes[0] & 0x80) != 0;
    let rsv = header_bytes[0] & 0x70;
    if rsv != 0 {
        return Err(WsDecodeError::ProtocolError("non-zero RSV bits"));
    }
    let Some(opcode) = WsOpcode::from_u8(header_bytes[0] & 0x0F) else {
        return Err(WsDecodeError::ProtocolError("unknown opcode"));
    };
    let masked = (header_bytes[1] & 0x80) != 0;
    if !masked {
        return Err(WsDecodeError::ProtocolError("client frame must be masked"));
    }

    let len_code = header_bytes[1] & 0x7F;
    let payload = tokio::time::timeout(
        WS_FRAME_READ_TIMEOUT,
        read_masked_payload(reader, opcode, fin, len_code, max_payload),
    )
    .await
    .map_err(|_| WsDecodeError::ReadTimeout)??;

    Ok(Some((fin, opcode, payload)))
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "RFC 6455 frame FIN bit flag"
)]
async fn read_masked_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    opcode: WsOpcode,
    fin: bool,
    len_code: u8,
    max_payload: usize,
) -> Result<Bytes, WsDecodeError> {
    let payload_len = read_payload_len(reader, len_code).await?;

    if opcode.is_control() && (!fin || payload_len > 125) {
        return Err(WsDecodeError::ProtocolError(
            "control frame must not be fragmented or exceed 125 bytes",
        ));
    }
    if payload_len > max_payload {
        return Err(WsDecodeError::MessageTooBig);
    }

    let mut mask_key = [0u8; 4];
    read_exact_mapped(reader, &mut mask_key).await?;

    let mut payload = vec![0u8; payload_len];
    read_exact_mapped(reader, &mut payload).await?;
    for (idx, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask_key[idx & 3];
    }
    Ok(Bytes::from(payload))
}

async fn read_exact_mapped<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<(), WsDecodeError> {
    reader.read_exact(buf).await.map(|_| ()).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            WsDecodeError::UnexpectedEof
        } else {
            WsDecodeError::Io
        }
    })
}

async fn read_payload_len<R: AsyncRead + Unpin>(
    reader: &mut R,
    len_code: u8,
) -> Result<usize, WsDecodeError> {
    match len_code {
        0..=125 => Ok(usize::from(len_code)),
        126 => {
            let mut ext = [0u8; 2];
            read_exact_mapped(reader, &mut ext).await?;
            let len = u16::from_be_bytes(ext);
            if len < 126 {
                return Err(WsDecodeError::ProtocolError(
                    "non-canonical 16-bit payload length",
                ));
            }
            Ok(usize::from(len))
        }
        127 => {
            let mut ext = [0u8; 8];
            read_exact_mapped(reader, &mut ext).await?;
            let len = u64::from_be_bytes(ext);
            if (len & (1 << 63)) != 0 || u16::try_from(len).is_ok() {
                return Err(WsDecodeError::ProtocolError(
                    "invalid or non-canonical 64-bit payload length",
                ));
            }
            usize::try_from(len).map_err(|_| WsDecodeError::MessageTooBig)
        }
        _ => Err(WsDecodeError::ProtocolError("invalid length prefix")),
    }
}

/// 写出服务端无掩码 RFC 6455 帧（零拷贝借用负载字节）。
pub async fn write_server_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &WsFrame,
) -> std::io::Result<()> {
    let mut close_buf = [0u8; 125];
    let (opcode, payload_slice): (u8, &[u8]) = match frame {
        WsFrame::Text(b) => (WsOpcode::Text.as_u8(), b.as_ref()),
        WsFrame::Binary(b) => (WsOpcode::Binary.as_u8(), b.as_ref()),
        WsFrame::Ping(b) => (WsOpcode::Ping.as_u8(), b.as_ref()),
        WsFrame::Pong(b) => (WsOpcode::Pong.as_u8(), b.as_ref()),
        WsFrame::Close { code, reason } => {
            close_buf[0..2].copy_from_slice(&code.to_be_bytes());
            let mut end = reason.len().min(123);
            while end > 0 && !reason.is_char_boundary(end) {
                end -= 1;
            }
            close_buf[2..2 + end].copy_from_slice(&reason.as_bytes()[..end]);
            (WsOpcode::Close.as_u8(), &close_buf[..2 + end])
        }
    };

    let len = payload_slice.len();
    let mut head = [0u8; 10];
    let head_len = if len <= 125 {
        head[0] = 0x80 | opcode;
        head[1] = u8::try_from(len).unwrap_or(125);
        2
    } else if let Ok(len16) = u16::try_from(len) {
        head[0] = 0x80 | opcode;
        head[1] = 126;
        head[2..4].copy_from_slice(&len16.to_be_bytes());
        4
    } else {
        head[0] = 0x80 | opcode;
        head[1] = 127;
        head[2..10].copy_from_slice(&u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
        10
    };

    writer.write_all(&head[..head_len]).await?;
    if !payload_slice.is_empty() {
        writer.write_all(payload_slice).await?;
    }
    writer.flush().await
}

/// 重组跨帧分片的 Text/Binary 数据帧（控制帧在外部优先处理）。
#[derive(Debug, Default)]
pub struct WsAssembler {
    in_progress: Option<(WsOpcode, BytesMut)>,
}

impl WsAssembler {
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "RFC 6455 frame FIN bit flag"
    )]
    pub fn push(
        &mut self,
        fin: bool,
        opcode: WsOpcode,
        payload: Bytes,
        max_bytes: usize,
    ) -> Result<Option<WsFrame>, WsDecodeError> {
        match opcode {
            WsOpcode::Text | WsOpcode::Binary => {
                if self.in_progress.is_some() {
                    return Err(WsDecodeError::ProtocolError(
                        "new data frame started before previous fragmented message finished",
                    ));
                }
                if fin {
                    return Self::finalize_frame(opcode, payload);
                }
                if payload.len() > max_bytes {
                    return Err(WsDecodeError::MessageTooBig);
                }
                let mut buf = BytesMut::with_capacity(payload.len());
                buf.extend_from_slice(&payload);
                self.in_progress = Some((opcode, buf));
                Ok(None)
            }
            WsOpcode::Continuation => {
                let Some((_, ref mut buf)) = self.in_progress else {
                    return Err(WsDecodeError::ProtocolError(
                        "unexpected continuation frame without active message",
                    ));
                };
                if buf.len().saturating_add(payload.len()) > max_bytes {
                    self.in_progress = None;
                    return Err(WsDecodeError::MessageTooBig);
                }
                buf.extend_from_slice(&payload);
                if fin {
                    let (orig_op, finished) = self.in_progress.take().expect("checked above");
                    Self::finalize_frame(orig_op, finished.freeze())
                } else {
                    Ok(None)
                }
            }
            _ => Err(WsDecodeError::ProtocolError("unexpected control opcode")),
        }
    }

    fn finalize_frame(opcode: WsOpcode, payload: Bytes) -> Result<Option<WsFrame>, WsDecodeError> {
        match opcode {
            WsOpcode::Text => {
                if std::str::from_utf8(&payload).is_err() {
                    return Err(WsDecodeError::InvalidUtf8);
                }
                Ok(Some(WsFrame::Text(payload)))
            }
            WsOpcode::Binary => Ok(Some(WsFrame::Binary(payload))),
            _ => Err(WsDecodeError::ProtocolError("invalid assembled opcode")),
        }
    }
}

fn encode_server_msg(msg: &WsServerMessage) -> Option<WsFrame> {
    serde_json::to_vec(msg)
        .ok()
        .map(|bytes| WsFrame::Text(Bytes::from(bytes)))
}

struct WsConnShared {
    principal: AuthPrincipal,
    state: Arc<ServerState>,
    started_at: Instant,
    last_activity_ms: AtomicU64,
}

impl WsConnShared {
    fn touch(&self) {
        let elapsed = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_activity_ms.store(elapsed, Ordering::Relaxed);
    }

    fn idle_duration(&self) -> Duration {
        let now_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

async fn run_ws_connection(
    on_upgrade: hyper::upgrade::OnUpgrade,
    principal: AuthPrincipal,
    state: Arc<ServerState>,
    _permit: OwnedSemaphorePermit,
) {
    let Ok(upgraded) = on_upgrade.await else {
        return;
    };
    let io = TokioIo::new(upgraded);
    let (reader, writer) = tokio::io::split(io);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<WsFrame>(WS_CTRL_QUEUE_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel::<WsFrame>(WS_OUTBOUND_QUEUE_CAPACITY);
    let (conn_closed_tx, conn_closed_rx) = watch::channel(false);

    if let Some(hello) = encode_server_msg(&WsServerMessage::Hello {
        version: env!("CARGO_PKG_VERSION"),
        principal: principal.label(),
    }) {
        let _ = ctrl_tx.try_send(hello);
    }

    let shared = Arc::new(WsConnShared {
        principal,
        state: Arc::clone(&state),
        started_at: Instant::now(),
        last_activity_ms: AtomicU64::new(0),
    });

    let mut writer_handle = tokio::spawn(run_ws_writer(
        writer,
        ctrl_rx,
        event_rx,
        Arc::clone(&shared),
        conn_closed_tx,
    ));

    run_ws_reader(reader, shared, ctrl_tx, event_tx, conn_closed_rx).await;

    if tokio::time::timeout(
        WS_SHUTDOWN_DRAIN_TIMEOUT + Duration::from_millis(200),
        &mut writer_handle,
    )
    .await
    .is_err()
    {
        writer_handle.abort();
    }
}

async fn run_ws_writer<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut ctrl_rx: mpsc::Receiver<WsFrame>,
    mut event_rx: mpsc::Receiver<WsFrame>,
    shared: Arc<WsConnShared>,
    conn_closed_tx: watch::Sender<bool>,
) {
    let heartbeat = shared.state.heartbeat_interval.max(Duration::from_secs(1));
    let idle_limit = heartbeat.saturating_mul(2);
    let mut shutdown_rx = shared.state.shutdown_rx.clone();
    let mut ticker = tokio::time::interval(heartbeat);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // skip immediate first tick
    let mut event_open = true;

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    write_shutdown_sequence(&mut writer).await;
                    break;
                }
            }
            maybe_ctrl = ctrl_rx.recv() => {
                let Some(frame) = maybe_ctrl else {
                    break;
                };
                let is_close = matches!(frame, WsFrame::Close { .. });
                if write_server_frame(&mut writer, &frame).await.is_err() || is_close {
                    break;
                }
            }
            maybe_event = event_rx.recv(), if event_open => {
                let Some(frame) = maybe_event else {
                    event_open = false;
                    continue;
                };
                if write_server_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if !shared.state.web_auth.is_principal_active(&shared.principal) {
                    let _ = tokio::time::timeout(
                        WS_SHUTDOWN_DRAIN_TIMEOUT,
                        write_server_frame(
                            &mut writer,
                            &WsFrame::Close {
                                code: CLOSE_SESSION_REVOKED,
                                reason: "session revoked".to_string(),
                            },
                        ),
                    ).await;
                    break;
                }
                if shared.idle_duration() >= idle_limit {
                    let _ = tokio::time::timeout(
                        WS_SHUTDOWN_DRAIN_TIMEOUT,
                        write_server_frame(
                            &mut writer,
                            &WsFrame::Close {
                                code: CLOSE_GOING_AWAY,
                                reason: "ping timeout".to_string(),
                            },
                        ),
                    ).await;
                    break;
                }
                if write_server_frame(&mut writer, &WsFrame::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = conn_closed_tx.send(true);
}

async fn write_shutdown_sequence<W: AsyncWrite + Unpin>(writer: &mut W) {
    let deadline = tokio::time::Instant::now() + WS_SHUTDOWN_DRAIN_TIMEOUT;
    if let Some(shutdown_frame) = encode_server_msg(&WsServerMessage::Shutdown) {
        let _ =
            tokio::time::timeout_at(deadline, write_server_frame(writer, &shutdown_frame)).await;
    }
    let _ = tokio::time::timeout_at(
        deadline,
        write_server_frame(
            writer,
            &WsFrame::Close {
                code: CLOSE_GOING_AWAY,
                reason: "server shutdown".to_string(),
            },
        ),
    )
    .await;
}

async fn send_ctrl_frame(ctrl_tx: &mpsc::Sender<WsFrame>, frame: WsFrame) -> Result<(), ()> {
    tokio::time::timeout(WS_CTRL_SEND_TIMEOUT, ctrl_tx.send(frame))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn run_ws_reader<R: AsyncRead + Unpin>(
    mut reader: R,
    shared: Arc<WsConnShared>,
    ctrl_tx: mpsc::Sender<WsFrame>,
    event_tx: mpsc::Sender<WsFrame>,
    mut conn_closed_rx: watch::Receiver<bool>,
) {
    let mut assembler = WsAssembler::default();
    let mut subscriptions: HashMap<String, JoinHandle<()>> = HashMap::new();
    let mut rpc_tasks: JoinSet<()> = JoinSet::new();
    let rpc_semaphore = Arc::new(Semaphore::new(MAX_WS_CONCURRENT_RPCS));
    let mut shutdown_rx = shared.state.shutdown_rx.clone();

    loop {
        while rpc_tasks.try_join_next().is_some() {}

        let frame_res = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            closed = conn_closed_rx.changed() => {
                if closed.is_err() || *conn_closed_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_raw_frame(&mut reader, MAX_WS_MESSAGE_BYTES) => res,
        };

        let (fin, opcode, payload) = match frame_res {
            Ok(Some(parts)) => {
                shared.touch();
                parts
            }
            Ok(None) | Err(WsDecodeError::UnexpectedEof | WsDecodeError::Io) => break,
            Err(WsDecodeError::ReadTimeout) => {
                let _ = send_ctrl_frame(
                    &ctrl_tx,
                    WsFrame::Close {
                        code: CLOSE_GOING_AWAY,
                        reason: "frame read timeout".to_string(),
                    },
                )
                .await;
                break;
            }
            Err(err) => {
                let code = match err {
                    WsDecodeError::MessageTooBig => CLOSE_MESSAGE_TOO_BIG,
                    WsDecodeError::InvalidUtf8 => CLOSE_INVALID_UTF8,
                    _ => CLOSE_PROTOCOL_ERROR,
                };
                let _ = send_ctrl_frame(
                    &ctrl_tx,
                    WsFrame::Close {
                        code,
                        reason: "protocol error".to_string(),
                    },
                )
                .await;
                break;
            }
        };

        if opcode.is_control() {
            if handle_control_frame(opcode, payload, &ctrl_tx)
                .await
                .is_err()
            {
                break;
            }
            continue;
        }

        let frame = match assembler.push(fin, opcode, payload, MAX_WS_MESSAGE_BYTES) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(err) => {
                let code = match err {
                    WsDecodeError::MessageTooBig => CLOSE_MESSAGE_TOO_BIG,
                    WsDecodeError::InvalidUtf8 => CLOSE_INVALID_UTF8,
                    _ => CLOSE_PROTOCOL_ERROR,
                };
                let _ = send_ctrl_frame(
                    &ctrl_tx,
                    WsFrame::Close {
                        code,
                        reason: "invalid message".to_string(),
                    },
                )
                .await;
                break;
            }
        };

        match frame {
            WsFrame::Binary(_) => {
                if send_ws_error(
                    &ctrl_tx,
                    "unsupported_frame_type",
                    "only UTF-8 text JSON frames are supported",
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            WsFrame::Text(bytes) => {
                if handle_client_text(
                    &bytes,
                    &shared,
                    &ctrl_tx,
                    &event_tx,
                    &mut subscriptions,
                    &mut rpc_tasks,
                    &rpc_semaphore,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            _ => {}
        }
    }

    rpc_tasks.abort_all();
    for (_, handle) in subscriptions.drain() {
        handle.abort();
    }
}

async fn handle_control_frame(
    opcode: WsOpcode,
    payload: Bytes,
    ctrl_tx: &mpsc::Sender<WsFrame>,
) -> Result<(), ()> {
    match opcode {
        WsOpcode::Ping => send_ctrl_frame(ctrl_tx, WsFrame::Pong(payload)).await,
        WsOpcode::Close => {
            let reply_code = match validate_close_payload(&payload) {
                Ok(code) | Err(code) => code,
            };
            let _ = send_ctrl_frame(
                ctrl_tx,
                WsFrame::Close {
                    code: reply_code,
                    reason: String::new(),
                },
            )
            .await;
            Err(())
        }
        _ => Ok(()),
    }
}

async fn send_ws_error(
    ctrl_tx: &mpsc::Sender<WsFrame>,
    code: &str,
    message: &str,
) -> Result<(), ()> {
    let Some(frame) = encode_server_msg(&WsServerMessage::Error {
        code: code.to_string(),
        message: message.to_string(),
    }) else {
        return Ok(());
    };
    send_ctrl_frame(ctrl_tx, frame).await
}

async fn handle_client_text(
    bytes: &Bytes,
    shared: &Arc<WsConnShared>,
    ctrl_tx: &mpsc::Sender<WsFrame>,
    event_tx: &mpsc::Sender<WsFrame>,
    subscriptions: &mut HashMap<String, JoinHandle<()>>,
    rpc_tasks: &mut JoinSet<()>,
    rpc_semaphore: &Arc<Semaphore>,
) -> Result<(), ()> {
    let msg: WsClientMessage = match serde_json::from_slice(bytes) {
        Ok(m) => m,
        Err(err) => {
            return send_ws_error(
                ctrl_tx,
                "invalid_message",
                &format!("invalid JSON message: {err}"),
            )
            .await;
        }
    };

    match msg {
        WsClientMessage::Ping { ts } => {
            if let Some(frame) = encode_server_msg(&WsServerMessage::Pong { ts }) {
                send_ctrl_frame(ctrl_tx, frame).await?;
            }
        }
        WsClientMessage::Rpc { id, command, args } => {
            if !shared.state.web_auth.is_principal_active(&shared.principal) {
                let _ = send_ctrl_frame(
                    ctrl_tx,
                    WsFrame::Close {
                        code: CLOSE_SESSION_REVOKED,
                        reason: "session revoked".to_string(),
                    },
                )
                .await;
                return Err(());
            }
            if id.is_empty() || id.len() > 128 {
                return send_ws_error(ctrl_tx, "invalid_message", "rpc id must be 1..=128 chars")
                    .await;
            }
            let Ok(rpc_permit) = Arc::clone(rpc_semaphore).try_acquire_owned() else {
                let busy = WsServerMessage::RpcResult {
                    id,
                    ok: false,
                    data: None,
                    error: Some(WsErrorBody {
                        code: "too_many_concurrent_rpcs".to_string(),
                        message: "maximum concurrent RPCs per connection reached".to_string(),
                    }),
                };
                if let Some(frame) = encode_server_msg(&busy) {
                    send_ctrl_frame(ctrl_tx, frame).await?;
                }
                return Ok(());
            };
            let shared_cloned = Arc::clone(shared);
            let ctrl_cloned = ctrl_tx.clone();
            rpc_tasks.spawn(async move {
                let _rpc_permit = rpc_permit;
                let reply = match crate::web_rpc::execute_rpc_for_ws(
                    &shared_cloned.principal,
                    &command,
                    &args,
                    &shared_cloned.state,
                )
                .await
                {
                    Ok(data) => WsServerMessage::RpcResult {
                        id,
                        ok: true,
                        data: Some(data),
                        error: None,
                    },
                    Err((code, message)) => WsServerMessage::RpcResult {
                        id,
                        ok: false,
                        data: None,
                        error: Some(WsErrorBody { code, message }),
                    },
                };
                if let Some(frame) = encode_server_msg(&reply) {
                    let _ = send_ctrl_frame(&ctrl_cloned, frame).await;
                }
            });
        }
        WsClientMessage::Subscribe {
            session_id,
            min_tier,
            last_event_id,
        } => {
            if !shared.state.web_auth.is_principal_active(&shared.principal) {
                let _ = send_ctrl_frame(
                    ctrl_tx,
                    WsFrame::Close {
                        code: CLOSE_SESSION_REVOKED,
                        reason: "session revoked".to_string(),
                    },
                )
                .await;
                return Err(());
            }
            handle_ws_subscribe(
                session_id,
                min_tier,
                last_event_id,
                &shared.state,
                ctrl_tx,
                event_tx,
                subscriptions,
            )
            .await?;
        }
        WsClientMessage::Unsubscribe { session_id } => {
            if !is_valid_identifier(&session_id) {
                return send_ws_error(ctrl_tx, "invalid_session_id", "invalid session id").await;
            }
            if let Some(old) = subscriptions.remove(&session_id) {
                old.abort();
            }
            if let Some(frame) = encode_server_msg(&WsServerMessage::Unsubscribed { session_id }) {
                send_ctrl_frame(ctrl_tx, frame).await?;
            }
        }
    }
    Ok(())
}

async fn handle_ws_subscribe(
    session_id: String,
    min_tier_raw: Option<String>,
    last_event_id: Option<String>,
    state: &Arc<ServerState>,
    ctrl_tx: &mpsc::Sender<WsFrame>,
    event_tx: &mpsc::Sender<WsFrame>,
    subscriptions: &mut HashMap<String, JoinHandle<()>>,
) -> Result<(), ()> {
    if !is_valid_identifier(&session_id) {
        return send_ws_error(ctrl_tx, "invalid_session_id", "invalid session id").await;
    }
    let min_tier = match min_tier_raw.as_deref() {
        Some(raw) => match parse_attention_tier(raw) {
            Some(t) => t,
            None => {
                return send_ws_error(
                    ctrl_tx,
                    "invalid_min_tier",
                    "minTier must be detail, milestone, or decision",
                )
                .await;
            }
        },
        None => EventAttentionTier::Detail,
    };

    if !subscriptions.contains_key(&session_id)
        && subscriptions.len() >= MAX_WS_SUBSCRIPTIONS_PER_CONN
    {
        return send_ws_error(
            ctrl_tx,
            "subscription_limit_exceeded",
            "maximum subscriptions per WebSocket connection reached",
        )
        .await;
    }

    if let Some(old) = subscriptions.remove(&session_id) {
        old.abort();
    }

    let subscription =
        state
            .control_plane
            .event_bus()
            .subscribe(&session_id, min_tier, last_event_id.as_deref());
    if let Some(frame) = encode_server_msg(&WsServerMessage::Subscribed {
        session_id: session_id.clone(),
        replay_gap: subscription.replay_gap,
    }) {
        send_ctrl_frame(ctrl_tx, frame).await?;
    }

    let forward_tx = event_tx.clone();
    let sid_owned = session_id.clone();
    let handle = tokio::spawn(async move {
        forward_subscription_events(subscription, sid_owned, min_tier, forward_tx).await;
    });

    subscriptions.insert(session_id, handle);
    Ok(())
}

async fn forward_subscription_events(
    subscription: pony_agent_core::agent::sse_adapter::SseSubscription,
    sid_owned: String,
    min_tier: EventAttentionTier,
    forward_tx: mpsc::Sender<WsFrame>,
) {
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    let mut dropped_by_backpressure: u64 = 0;

    for env in subscription.replay {
        if seen_ids.contains(&env.event_id) {
            continue;
        }
        if seen_order.len() >= WS_SEEN_IDS_CAP {
            if let Some(old) = seen_order.pop_front() {
                seen_ids.remove(&old);
            }
        }
        seen_ids.insert(env.event_id.clone());
        seen_order.push_back(env.event_id.clone());
        if let Some(frame) = encode_server_msg(&WsServerMessage::Event {
            session_id: sid_owned.clone(),
            event: WsEventEnvelope::from(env),
        }) {
            if !try_push_event(&forward_tx, &sid_owned, frame, &mut dropped_by_backpressure) {
                return;
            }
        }
    }

    let mut live = subscription.rx;
    loop {
        match live.recv().await {
            Ok(env) => {
                if env.session_id != sid_owned
                    || !tier_meets_min(env.attention_tier, min_tier)
                    || seen_ids.contains(&env.event_id)
                {
                    continue;
                }
                if seen_order.len() >= WS_SEEN_IDS_CAP {
                    if let Some(old) = seen_order.pop_front() {
                        seen_ids.remove(&old);
                    }
                }
                seen_ids.insert(env.event_id.clone());
                seen_order.push_back(env.event_id.clone());
                if let Some(frame) = encode_server_msg(&WsServerMessage::Event {
                    session_id: sid_owned.clone(),
                    event: WsEventEnvelope::from(env),
                }) {
                    if !try_push_event(&forward_tx, &sid_owned, frame, &mut dropped_by_backpressure)
                    {
                        return;
                    }
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                dropped_by_backpressure = dropped_by_backpressure.saturating_add(skipped);
                flush_dropped_lagged(&forward_tx, &sid_owned, &mut dropped_by_backpressure);
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn try_push_event(
    forward_tx: &mpsc::Sender<WsFrame>,
    sid: &str,
    frame: WsFrame,
    dropped: &mut u64,
) -> bool {
    if !flush_dropped_lagged(forward_tx, sid, dropped) {
        return false;
    }
    match forward_tx.try_send(frame) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            *dropped = dropped.saturating_add(1);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

fn flush_dropped_lagged(forward_tx: &mpsc::Sender<WsFrame>, sid: &str, dropped: &mut u64) -> bool {
    if *dropped == 0 {
        return true;
    }
    let Some(lag_frame) = encode_server_msg(&WsServerMessage::StreamLagged {
        session_id: sid.to_string(),
        skipped: *dropped,
    }) else {
        return true;
    };
    match forward_tx.try_send(lag_frame) {
        Ok(()) => {
            *dropped = 0;
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_client_frame(
        fin: bool,
        opcode: u8,
        mask: Option<[u8; 4]>,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(if fin { 0x80 } else { 0x00 } | (opcode & 0x0F));
        let mask_bit = if mask.is_some() { 0x80 } else { 0x00 };
        if payload.len() <= 125 {
            out.push(mask_bit | (payload.len() as u8));
        } else if payload.len() <= usize::from(u16::MAX) {
            out.push(mask_bit | 126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(mask_bit | 127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        if let Some(m) = mask {
            out.extend_from_slice(&m);
            for (i, &b) in payload.iter().enumerate() {
                out.push(b ^ m[i & 3]);
            }
        } else {
            out.extend_from_slice(payload);
        }
        out
    }

    #[test]
    fn compute_accept_key_matches_rfc6455_vector() {
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn validate_upgrade_headers_checks_version_connection_key_and_duplicates() {
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        headers.insert("sec-websocket-version", HeaderValue::from_static("13"));
        headers.insert(
            "sec-websocket-key",
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        assert!(validate_upgrade_headers(&headers).is_ok());

        // Wrong version -> 426
        let mut bad_ver = headers.clone();
        bad_ver.insert("sec-websocket-version", HeaderValue::from_static("12"));
        assert_eq!(
            validate_upgrade_headers(&bad_ver).unwrap_err().status(),
            StatusCode::UPGRADE_REQUIRED
        );

        // Duplicate Sec-WebSocket-Key -> 400
        let mut dup_key = headers.clone();
        dup_key.append(
            "sec-websocket-key",
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        assert_eq!(
            validate_upgrade_headers(&dup_key).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );

        // Duplicate Sec-WebSocket-Version -> 400
        let mut dup_ver = headers.clone();
        dup_ver.append("sec-websocket-version", HeaderValue::from_static("8"));
        assert_eq!(
            validate_upgrade_headers(&dup_ver).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );

        // Bad key length -> 400
        let mut bad_key = headers.clone();
        bad_key.insert("sec-websocket-key", HeaderValue::from_static("AQID"));
        assert_eq!(
            validate_upgrade_headers(&bad_key).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn validate_close_payload_enforces_rfc6455_codes_and_utf8() {
        assert_eq!(validate_close_payload(&[]), Ok(CLOSE_NORMAL));
        assert_eq!(validate_close_payload(&[0x03]), Err(CLOSE_PROTOCOL_ERROR));
        assert_eq!(
            validate_close_payload(&1000u16.to_be_bytes()),
            Ok(CLOSE_NORMAL)
        );
        assert_eq!(
            validate_close_payload(&1005u16.to_be_bytes()),
            Err(CLOSE_PROTOCOL_ERROR)
        );
        assert_eq!(
            validate_close_payload(&1006u16.to_be_bytes()),
            Err(CLOSE_PROTOCOL_ERROR)
        );
        assert_eq!(
            validate_close_payload(&999u16.to_be_bytes()),
            Err(CLOSE_PROTOCOL_ERROR)
        );
        assert_eq!(
            validate_close_payload(&2999u16.to_be_bytes()),
            Err(CLOSE_PROTOCOL_ERROR)
        );
        assert_eq!(
            validate_close_payload(&3000u16.to_be_bytes()),
            Ok(CLOSE_NORMAL)
        );
        assert_eq!(
            validate_close_payload(&5000u16.to_be_bytes()),
            Err(CLOSE_PROTOCOL_ERROR)
        );
        // Invalid UTF-8 in reason -> 1007
        let mut bad_utf8 = 1000u16.to_be_bytes().to_vec();
        bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
        assert_eq!(validate_close_payload(&bad_utf8), Err(CLOSE_INVALID_UTF8));
    }

    #[tokio::test]
    async fn frame_codec_roundtrips_and_enforces_rfc6455_rules() {
        // 7-bit & 16-bit masked client frames
        let small = encode_client_frame(true, 0x1, Some([1, 2, 3, 4]), b"hello");
        let mut slice = small.as_slice();
        let (fin, op, payload) = read_raw_frame(&mut slice, MAX_WS_MESSAGE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert!(fin);
        assert_eq!(op, WsOpcode::Text);
        assert_eq!(payload.as_ref(), b"hello");

        let medium_data = vec![b'a'; 300];
        let medium = encode_client_frame(true, 0x1, Some([9, 8, 7, 6]), &medium_data);
        let mut m_slice = medium.as_slice();
        let (_, _, m_payload) = read_raw_frame(&mut m_slice, MAX_WS_MESSAGE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m_payload.len(), 300);

        // Unmasked client frame rejected
        let unmasked = encode_client_frame(true, 0x1, None, b"nope");
        let mut u_slice = unmasked.as_slice();
        assert!(matches!(
            read_raw_frame(&mut u_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Non-zero RSV bits rejected
        let mut rsv_bad = encode_client_frame(true, 0x1, Some([1, 2, 3, 4]), b"hi");
        rsv_bad[0] |= 0x40;
        let mut rsv_slice = rsv_bad.as_slice();
        assert!(matches!(
            read_raw_frame(&mut rsv_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Reserved opcode rejected
        let reserved = encode_client_frame(true, 0x3, Some([1, 2, 3, 4]), b"hi");
        let mut res_slice = reserved.as_slice();
        assert!(matches!(
            read_raw_frame(&mut res_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Fragmented control frame rejected
        let frag_ping = encode_client_frame(false, 0x9, Some([1, 2, 3, 4]), b"p");
        let mut fp_slice = frag_ping.as_slice();
        assert!(matches!(
            read_raw_frame(&mut fp_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Control frame >125B rejected
        let big_ping = encode_client_frame(true, 0x9, Some([1, 2, 3, 4]), &[0u8; 126]);
        let mut bp_slice = big_ping.as_slice();
        assert!(matches!(
            read_raw_frame(&mut bp_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Non-canonical 16-bit length rejected
        let non_canon = vec![0x81, 0x80 | 126, 0x00, 0x05, 1, 2, 3, 4, 0, 0, 0, 0, 0];
        let mut nc_slice = non_canon.as_slice();
        assert!(matches!(
            read_raw_frame(&mut nc_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // 64-bit length with MSB=1 rejected
        let msb_set = vec![0x81, 0x80 | 127, 0x80, 0, 0, 0, 0, 0, 0, 1, 1, 2, 3, 4];
        let mut msb_slice = msb_set.as_slice();
        assert!(matches!(
            read_raw_frame(&mut msb_slice, MAX_WS_MESSAGE_BYTES).await,
            Err(WsDecodeError::ProtocolError(_))
        ));

        // Oversized payload rejected with MessageTooBig
        let too_big = encode_client_frame(true, 0x1, Some([1, 2, 3, 4]), b"0123456789");
        let mut tb_slice = too_big.as_slice();
        assert_eq!(
            read_raw_frame(&mut tb_slice, 5).await,
            Err(WsDecodeError::MessageTooBig)
        );

        // Fragmented text assembly + invalid UTF-8 rejection
        let mut asm = WsAssembler::default();
        assert_eq!(
            asm.push(false, WsOpcode::Text, Bytes::from_static(b"hel"), 1024),
            Ok(None)
        );
        assert_eq!(
            asm.push(
                true,
                WsOpcode::Continuation,
                Bytes::from_static(b"lo"),
                1024
            ),
            Ok(Some(WsFrame::Text(Bytes::from_static(b"hello"))))
        );
        assert_eq!(
            asm.push(
                true,
                WsOpcode::Text,
                Bytes::from_static(&[0xFF, 0xFE]),
                1024
            ),
            Err(WsDecodeError::InvalidUtf8)
        );
    }
}

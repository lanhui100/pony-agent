//! P3-A：跨宿主机星型节点协议核心（单主控中心 + 反向连接边缘节点）。
//!
//! 架构红线：
//! - 严格星型拓扑（Single Hub + Reverse-Connected Edge Nodes），不引入多主/Gossip/一致性协议；
//! - 有界容量与输入长度校验，防止无界内存增长与 DoS；
//! - Hub 与 Edge 双侧 `command_id` 幂等去重，且 Hub 拒绝未派发伪造 `command_id` 的结果上报；
//! - 单调 `seq` 游标补发（`checked_add(1)` 防溢出），出现缺口立即 fail-closed 停止推进游标。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// 最大注册边缘节点数。
pub const MAX_REGISTERED_NODES: usize = 1024;
/// 单节点最大待执行指令队列长度。
pub const MAX_PENDING_COMMANDS_PER_NODE: usize = 512;
/// 单节点最大在途（已拉取未回报）指令追踪数。
pub const MAX_INFLIGHT_COMMANDS_PER_NODE: usize = 512;
/// 单节点最大已完成指令幂等缓存条数。
pub const MAX_COMPLETED_RESULTS_PER_NODE: usize = 1024;
/// 单节点最大已存储事件条数（环形窗口）。
pub const MAX_STORED_EVENTS_PER_NODE: usize = 4096;
/// 单次事件补发批次上限。
pub const MAX_EVENT_BATCH_SIZE: usize = 256;
/// 单次指令拉取上限。
pub const MAX_COMMAND_POLL_LIMIT: usize = 64;
/// 边缘节点离线事件缓冲上限。
pub const MAX_EDGE_OFFLINE_EVENTS: usize = 4096;
/// 边缘节点本地指令幂等缓存上限。
pub const MAX_EDGE_COMMAND_CACHE: usize = 1024;
/// 默认节点心跳租约超时（30 秒）。
pub const DEFAULT_NODE_LEASE_TIMEOUT_MS: u64 = 30_000;
/// 默认过期离线节点淘汰宽限期（1 小时）：达到 `max_nodes` 时优先淘汰超期 `Stale` 节点。
pub const DEFAULT_STALE_EVICTION_TTL_MS: u64 = 3_600_000;
/// 默认在途指令租约超时（60 秒）：超期未回报结果的在途指令自动回队重派，防止 `inflight` 永久死锁。
pub const DEFAULT_COMMAND_LEASE_TIMEOUT_MS: u64 = 60_000;
/// 单条指令 payload / 事件 payload / 结果 output 的最大 JSON 字节数（64 KiB）。
pub const MAX_NODE_PAYLOAD_BYTES: usize = 64 * 1024;
/// 指令结果错误文案最大字节数（4 KiB）。
pub const MAX_NODE_ERROR_LEN: usize = 4096;

/// 字段长度与数量约束上限。
pub const MAX_NODE_ID_LEN: usize = 128;
pub const MAX_HOSTNAME_LEN: usize = 255;
pub const MAX_VERSION_LEN: usize = 64;
pub const MAX_LABELS_COUNT: usize = 32;
pub const MAX_LABEL_KEY_LEN: usize = 64;
pub const MAX_LABEL_VALUE_LEN: usize = 256;
pub const MAX_COMMAND_ID_LEN: usize = 128;
pub const MAX_COMMAND_KIND_LEN: usize = 64;
pub const MAX_EVENT_KIND_LEN: usize = 64;

/// 星型节点协议错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StarNodeError {
    InvalidInput(String),
    NotFound(String),
    CapacityExceeded(String),
}

impl std::fmt::Display for StarNodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::CapacityExceeded(msg) => write!(f, "capacity exceeded: {msg}"),
        }
    }
}

impl std::error::Error for StarNodeError {}

/// 边缘节点在线状态（按租约心跳判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Online,
    Stale,
}

/// 边缘节点注册请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRegisterRequest {
    pub node_id: String,
    pub hostname: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// 边缘节点心跳请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHeartbeatRequest {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub labels: Option<BTreeMap<String, String>>,
}

/// 边缘节点公开快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRecord {
    pub node_id: String,
    pub hostname: String,
    pub version: String,
    pub labels: BTreeMap<String, String>,
    pub status: NodeStatus,
    pub registered_at_ms: u64,
    pub last_heartbeat_ms: u64,
    pub last_acked_event_seq: u64,
    pub pending_commands: usize,
    pub inflight_commands: usize,
}

/// 主控中心向边缘节点下发的指令。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCommand {
    pub command_id: String,
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub issued_at_ms: u64,
}

/// 指令入队回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueCommandOutcome {
    pub node_id: String,
    pub command_id: String,
    pub duplicate: bool,
    pub already_completed: bool,
}

/// 边缘节点回报的指令执行结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCommandResult {
    pub command_id: String,
    pub ok: bool,
    #[serde(default)]
    pub output: Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub completed_at_ms: u64,
}

/// 指令结果记录回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordResultOutcome {
    pub node_id: String,
    pub command_id: String,
    pub duplicate: bool,
}

/// 边缘节点上报的单条带单调序号事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeEvent {
    pub seq: u64,
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// 事件批次接收回执（支持缺口 fail-closed 报告）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventIngestAck {
    pub node_id: String,
    pub acked_seq: u64,
    pub accepted: usize,
    pub duplicates_skipped: usize,
    pub gap_detected: bool,
    pub expected_seq: Option<u64>,
    pub received_seq: Option<u64>,
}

/// 主控中心配置。
#[derive(Debug, Clone, Copy)]
pub struct StarNodeHubConfig {
    pub lease_timeout_ms: u64,
    pub stale_eviction_ttl_ms: u64,
    pub command_lease_timeout_ms: u64,
    pub max_nodes: usize,
    pub max_pending_commands_per_node: usize,
    pub max_inflight_commands_per_node: usize,
    pub max_completed_results_per_node: usize,
    pub max_stored_events_per_node: usize,
}

impl Default for StarNodeHubConfig {
    fn default() -> Self {
        Self {
            lease_timeout_ms: DEFAULT_NODE_LEASE_TIMEOUT_MS,
            stale_eviction_ttl_ms: DEFAULT_STALE_EVICTION_TTL_MS,
            command_lease_timeout_ms: DEFAULT_COMMAND_LEASE_TIMEOUT_MS,
            max_nodes: MAX_REGISTERED_NODES,
            max_pending_commands_per_node: MAX_PENDING_COMMANDS_PER_NODE,
            max_inflight_commands_per_node: MAX_INFLIGHT_COMMANDS_PER_NODE,
            max_completed_results_per_node: MAX_COMPLETED_RESULTS_PER_NODE,
            max_stored_events_per_node: MAX_STORED_EVENTS_PER_NODE,
        }
    }
}

#[derive(Debug)]
struct NodeSlot {
    node_id: String,
    hostname: String,
    version: String,
    labels: BTreeMap<String, String>,
    registered_at_ms: u64,
    last_heartbeat_ms: u64,
    pending_queue: VecDeque<NodeCommand>,
    pending_ids: HashSet<String>,
    inflight: HashMap<String, (NodeCommand, u64)>,
    completed_results: HashMap<String, NodeCommandResult>,
    completed_order: VecDeque<String>,
    last_acked_event_seq: u64,
    events: VecDeque<NodeEvent>,
}

impl NodeSlot {
    fn to_record(&self, now_ms: u64, lease_timeout_ms: u64) -> NodeRecord {
        let elapsed = now_ms.saturating_sub(self.last_heartbeat_ms);
        let status = if elapsed <= lease_timeout_ms {
            NodeStatus::Online
        } else {
            NodeStatus::Stale
        };
        NodeRecord {
            node_id: self.node_id.clone(),
            hostname: self.hostname.clone(),
            version: self.version.clone(),
            labels: self.labels.clone(),
            status,
            registered_at_ms: self.registered_at_ms,
            last_heartbeat_ms: self.last_heartbeat_ms,
            last_acked_event_seq: self.last_acked_event_seq,
            pending_commands: self.pending_queue.len(),
            inflight_commands: self.inflight.len(),
        }
    }
}

/// 星型拓扑单主控中心（线程安全、有界状态）。
#[derive(Debug)]
pub struct StarNodeHub {
    config: StarNodeHubConfig,
    nodes: Mutex<HashMap<String, NodeSlot>>,
}

impl Default for StarNodeHub {
    fn default() -> Self {
        Self::new(StarNodeHubConfig::default())
    }
}

impl StarNodeHub {
    #[must_use]
    pub fn new(config: StarNodeHubConfig) -> Self {
        Self {
            config,
            nodes: Mutex::new(HashMap::new()),
        }
    }

    /// 注册或重新注册边缘节点（保留已存在节点的命令队列与事件游标）。
    pub fn register_node(
        &self,
        req: NodeRegisterRequest,
        now_ms: u64,
    ) -> Result<NodeRecord, StarNodeError> {
        validate_identifier(&req.node_id, "nodeId", MAX_NODE_ID_LEN)?;
        validate_non_empty_text(&req.hostname, "hostname", MAX_HOSTNAME_LEN)?;
        validate_optional_text(&req.version, "version", MAX_VERSION_LEN)?;
        validate_labels(&req.labels)?;

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = nodes.get_mut(&req.node_id) {
            slot.hostname = req.hostname;
            slot.version = req.version;
            slot.labels = req.labels;
            slot.last_heartbeat_ms = now_ms;
            return Ok(slot.to_record(now_ms, self.config.lease_timeout_ms));
        }

        if nodes.len() >= self.config.max_nodes {
            let stale_victim = nodes
                .iter()
                .filter(|(_, slot)| {
                    let elapsed = now_ms.saturating_sub(slot.last_heartbeat_ms);
                    elapsed > self.config.lease_timeout_ms
                        && elapsed >= self.config.stale_eviction_ttl_ms
                })
                .min_by_key(|(_, slot)| slot.last_heartbeat_ms)
                .map(|(id, _)| id.clone());
            if let Some(victim_id) = stale_victim {
                nodes.remove(&victim_id);
            } else {
                return Err(StarNodeError::CapacityExceeded(format!(
                    "registered node limit ({}) reached",
                    self.config.max_nodes
                )));
            }
        }

        let slot = NodeSlot {
            node_id: req.node_id.clone(),
            hostname: req.hostname,
            version: req.version,
            labels: req.labels,
            registered_at_ms: now_ms,
            last_heartbeat_ms: now_ms,
            pending_queue: VecDeque::new(),
            pending_ids: HashSet::new(),
            inflight: HashMap::new(),
            completed_results: HashMap::new(),
            completed_order: VecDeque::new(),
            last_acked_event_seq: 0,
            events: VecDeque::new(),
        };
        let record = slot.to_record(now_ms, self.config.lease_timeout_ms);
        nodes.insert(req.node_id, slot);
        Ok(record)
    }

    /// 续约节点心跳；节点未注册时返回 `NotFound`（供边缘端检测 Hub 重启并自动重注册）。
    pub fn heartbeat(
        &self,
        node_id: &str,
        req: NodeHeartbeatRequest,
        now_ms: u64,
    ) -> Result<NodeRecord, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        if let Some(ver) = req.version.as_deref() {
            validate_optional_text(ver, "version", MAX_VERSION_LEN)?;
        }
        if let Some(labels) = req.labels.as_ref() {
            validate_labels(labels)?;
        }

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get_mut(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;
        if let Some(ver) = req.version {
            slot.version = ver;
        }
        if let Some(labels) = req.labels {
            slot.labels = labels;
        }
        slot.last_heartbeat_ms = now_ms;
        Ok(slot.to_record(now_ms, self.config.lease_timeout_ms))
    }

    /// 列出全部已注册节点（按 `node_id` 字典序稳定输出）。
    #[must_use]
    pub fn list_nodes(&self, now_ms: u64) -> Vec<NodeRecord> {
        let nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut records: Vec<NodeRecord> = nodes
            .values()
            .map(|slot| slot.to_record(now_ms, self.config.lease_timeout_ms))
            .collect();
        records.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        records
    }

    /// 向指定节点入队指令（按 `command_id` 幂等去重）。
    pub fn enqueue_command(
        &self,
        node_id: &str,
        mut cmd: NodeCommand,
        now_ms: u64,
    ) -> Result<EnqueueCommandOutcome, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        validate_identifier(&cmd.command_id, "commandId", MAX_COMMAND_ID_LEN)?;
        validate_non_empty_text(&cmd.kind, "kind", MAX_COMMAND_KIND_LEN)?;
        validate_json_size(&cmd.payload, "command.payload", MAX_NODE_PAYLOAD_BYTES)?;
        if cmd.issued_at_ms == 0 {
            cmd.issued_at_ms = now_ms;
        }

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get_mut(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;

        if slot.completed_results.contains_key(&cmd.command_id) {
            return Ok(EnqueueCommandOutcome {
                node_id: node_id.to_string(),
                command_id: cmd.command_id,
                duplicate: true,
                already_completed: true,
            });
        }
        if slot.pending_ids.contains(&cmd.command_id) || slot.inflight.contains_key(&cmd.command_id)
        {
            return Ok(EnqueueCommandOutcome {
                node_id: node_id.to_string(),
                command_id: cmd.command_id,
                duplicate: true,
                already_completed: false,
            });
        }
        if slot.pending_queue.len() >= self.config.max_pending_commands_per_node {
            return Err(StarNodeError::CapacityExceeded(format!(
                "pending command queue limit ({}) reached for node `{node_id}`",
                self.config.max_pending_commands_per_node
            )));
        }

        slot.pending_ids.insert(cmd.command_id.clone());
        let command_id = cmd.command_id.clone();
        slot.pending_queue.push_back(cmd);
        Ok(EnqueueCommandOutcome {
            node_id: node_id.to_string(),
            command_id,
            duplicate: false,
            already_completed: false,
        })
    }

    /// 边缘节点拉取待执行指令，拉取后迁入 `inflight` 集合等待结果回报。
    pub fn poll_commands(
        &self,
        node_id: &str,
        limit: usize,
    ) -> Result<Vec<NodeCommand>, StarNodeError> {
        self.poll_commands_at(node_id, limit, now_unix_ms())
    }

    /// 按显式时间戳拉取待执行指令：先回收租约已过期的在途指令回队，避免单次回报失败造成永久死锁。
    pub fn poll_commands_at(
        &self,
        node_id: &str,
        limit: usize,
        now_ms: u64,
    ) -> Result<Vec<NodeCommand>, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        let capped = limit.clamp(1, MAX_COMMAND_POLL_LIMIT);

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get_mut(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;

        let expired_ids: Vec<String> = slot
            .inflight
            .iter()
            .filter(|(_, (_, dispatched_at))| {
                now_ms.saturating_sub(*dispatched_at) >= self.config.command_lease_timeout_ms
            })
            .map(|(id, _)| id.clone())
            .collect();
        for cmd_id in expired_ids {
            if slot.completed_results.contains_key(&cmd_id)
                || slot.pending_ids.contains(&cmd_id)
            {
                slot.inflight.remove(&cmd_id);
                continue;
            }
            if slot.pending_queue.len() >= self.config.max_pending_commands_per_node {
                continue;
            }
            if let Some((cmd, _)) = slot.inflight.remove(&cmd_id) {
                slot.pending_ids.insert(cmd_id);
                slot.pending_queue.push_front(cmd);
            }
        }

        let mut drained = Vec::new();
        while drained.len() < capped {
            if slot.inflight.len() >= self.config.max_inflight_commands_per_node {
                break;
            }
            let Some(cmd) = slot.pending_queue.pop_front() else {
                break;
            };
            slot.pending_ids.remove(&cmd.command_id);
            slot.inflight
                .insert(cmd.command_id.clone(), (cmd.clone(), now_ms));
            drained.push(cmd);
        }
        Ok(drained)
    }

    /// 记录边缘节点回报的指令结果。
    ///
    /// 安全约束：必须拒绝未派发的伪造 `command_id`（返回 `NotFound`），防止幂等缓存投毒与驱逐。
    pub fn record_command_result(
        &self,
        node_id: &str,
        mut result: NodeCommandResult,
        now_ms: u64,
    ) -> Result<RecordResultOutcome, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        validate_identifier(&result.command_id, "commandId", MAX_COMMAND_ID_LEN)?;
        validate_json_size(&result.output, "result.output", MAX_NODE_PAYLOAD_BYTES)?;
        if let Some(err_text) = result.error.as_deref() {
            validate_optional_text(err_text, "result.error", MAX_NODE_ERROR_LEN)?;
        }
        if result.completed_at_ms == 0 {
            result.completed_at_ms = now_ms;
        }

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get_mut(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;

        if slot.completed_results.contains_key(&result.command_id) {
            return Ok(RecordResultOutcome {
                node_id: node_id.to_string(),
                command_id: result.command_id,
                duplicate: true,
            });
        }

        let was_inflight = slot.inflight.remove(&result.command_id).is_some();
        if !was_inflight {
            return Err(StarNodeError::NotFound(format!(
                "command `{}` was not dispatched to node `{node_id}`",
                result.command_id
            )));
        }

        if slot.completed_results.len() >= self.config.max_completed_results_per_node {
            if let Some(evicted_id) = slot.completed_order.pop_front() {
                slot.completed_results.remove(&evicted_id);
            }
        }
        let command_id = result.command_id.clone();
        slot.completed_order.push_back(command_id.clone());
        slot.completed_results.insert(command_id.clone(), result);

        Ok(RecordResultOutcome {
            node_id: node_id.to_string(),
            command_id,
            duplicate: false,
        })
    }

    /// 查询指定节点的单条指令执行结果。
    pub fn get_command_result(
        &self,
        node_id: &str,
        command_id: &str,
    ) -> Result<NodeCommandResult, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        validate_identifier(command_id, "commandId", MAX_COMMAND_ID_LEN)?;

        let nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;
        slot.completed_results
            .get(command_id)
            .cloned()
            .ok_or_else(|| {
                StarNodeError::NotFound(format!(
                    "result for command `{command_id}` on node `{node_id}` not found"
                ))
            })
    }

    /// 接收边缘节点按单调 `seq` 上报的事件批次。
    ///
    /// - 使用 `checked_add(1)` 防止 `u64::MAX` 溢出；
    /// - 已确认序号（`seq <= last_acked_event_seq`）幂等跳过；
    /// - 出现缺口（`seq > expected`）立即 fail-closed 停止推进游标并中止处理本批后续事件。
    pub fn ingest_events(
        &self,
        node_id: &str,
        events: Vec<NodeEvent>,
        now_ms: u64,
    ) -> Result<EventIngestAck, StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        if events.len() > MAX_EVENT_BATCH_SIZE {
            return Err(StarNodeError::InvalidInput(format!(
                "event batch size {} exceeds limit {MAX_EVENT_BATCH_SIZE}",
                events.len()
            )));
        }
        for evt in &events {
            if evt.seq == 0 {
                return Err(StarNodeError::InvalidInput(
                    "event seq must be >= 1".to_string(),
                ));
            }
            validate_non_empty_text(&evt.kind, "event.kind", MAX_EVENT_KIND_LEN)?;
            validate_json_size(&evt.payload, "event.payload", MAX_NODE_PAYLOAD_BYTES)?;
        }

        let mut nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get_mut(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;

        let mut accepted = 0usize;
        let mut duplicates_skipped = 0usize;
        let mut gap_detected = false;
        let mut expected_seq = None;
        let mut received_seq = None;

        for mut evt in events {
            if evt.seq <= slot.last_acked_event_seq {
                duplicates_skipped += 1;
                continue;
            }
            let Some(next_expected) = slot.last_acked_event_seq.checked_add(1) else {
                return Err(StarNodeError::CapacityExceeded(format!(
                    "event sequence cursor overflow for node `{node_id}`"
                )));
            };
            if evt.seq != next_expected {
                gap_detected = true;
                expected_seq = Some(next_expected);
                received_seq = Some(evt.seq);
                break;
            }
            if evt.timestamp_ms == 0 {
                evt.timestamp_ms = now_ms;
            }
            if slot.events.len() >= self.config.max_stored_events_per_node {
                let _ = slot.events.pop_front();
            }
            slot.events.push_back(evt);
            slot.last_acked_event_seq = next_expected;
            accepted += 1;
        }

        Ok(EventIngestAck {
            node_id: node_id.to_string(),
            acked_seq: slot.last_acked_event_seq,
            accepted,
            duplicates_skipped,
            gap_detected,
            expected_seq,
            received_seq,
        })
    }

    /// 读取指定节点在 `after_seq` 之后存储的事件列表。
    pub fn list_events(
        &self,
        node_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<(u64, Vec<NodeEvent>), StarNodeError> {
        validate_identifier(node_id, "nodeId", MAX_NODE_ID_LEN)?;
        let capped = limit.clamp(1, MAX_EVENT_BATCH_SIZE);

        let nodes = self.nodes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = nodes
            .get(node_id)
            .ok_or_else(|| StarNodeError::NotFound(format!("node `{node_id}` not registered")))?;

        let items: Vec<NodeEvent> = slot
            .events
            .iter()
            .filter(|evt| evt.seq > after_seq)
            .take(capped)
            .cloned()
            .collect();
        Ok((slot.last_acked_event_seq, items))
    }
}

/// 边缘节点本地运行态：负责离线事件缓冲、冷启动游标对齐与边缘侧 `command_id` 幂等缓存。
#[derive(Debug)]
pub struct EdgeNodeState {
    node_id: String,
    next_event_seq: u64,
    offline_events: VecDeque<NodeEvent>,
    max_offline_events: usize,
    executed_results: HashMap<String, NodeCommandResult>,
    executed_order: VecDeque<String>,
    max_executed_cache: usize,
}

impl EdgeNodeState {
    pub fn new(node_id: impl Into<String>) -> Result<Self, StarNodeError> {
        let node_id = node_id.into();
        validate_identifier(&node_id, "nodeId", MAX_NODE_ID_LEN)?;
        Ok(Self {
            node_id,
            next_event_seq: 1,
            offline_events: VecDeque::new(),
            max_offline_events: MAX_EDGE_OFFLINE_EVENTS,
            executed_results: HashMap::new(),
            executed_order: VecDeque::new(),
            max_executed_cache: MAX_EDGE_COMMAND_CACHE,
        })
    }

    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    #[must_use]
    pub fn next_event_seq(&self) -> u64 {
        self.next_event_seq
    }

    #[must_use]
    pub fn buffered_event_count(&self) -> usize {
        self.offline_events.len()
    }

    /// 冷启动或重连时按 Hub 已确认游标对齐本地下一事件序号（只前进不回退，防 `u64::MAX` 溢出）。
    pub fn sync_cursor_on_cold_start(&mut self, hub_acked_seq: u64) -> Result<u64, StarNodeError> {
        let target_next = hub_acked_seq.checked_add(1).ok_or_else(|| {
            StarNodeError::CapacityExceeded("hub event sequence cursor overflow".to_string())
        })?;
        self.ack_events_up_to(hub_acked_seq);
        if target_next > self.next_event_seq {
            self.next_event_seq = target_next;
        }
        Ok(self.next_event_seq)
    }

    /// Hub 重启（心跳返回 404 并重新注册）导致主控游标重置时，重基线本地离线事件序号。
    ///
    /// 若 `hub_acked_seq + 1 < self.next_event_seq`，按原顺序将未确认离线事件从 `hub_acked_seq + 1`
    /// 起连续重新编号，防止边缘端陷入永久 `gap_detected` 死循环；否则等价于 `sync_cursor_on_cold_start`。
    pub fn rebaseline_after_hub_reset(&mut self, hub_acked_seq: u64) -> Result<u64, StarNodeError> {
        let target_next = hub_acked_seq.checked_add(1).ok_or_else(|| {
            StarNodeError::CapacityExceeded("hub event sequence cursor overflow".to_string())
        })?;
        if target_next >= self.next_event_seq {
            return self.sync_cursor_on_cold_start(hub_acked_seq);
        }
        let mut cursor = target_next;
        for evt in &mut self.offline_events {
            evt.seq = cursor;
            cursor = cursor.checked_add(1).ok_or_else(|| {
                StarNodeError::CapacityExceeded("edge event sequence overflow".to_string())
            })?;
        }
        self.next_event_seq = cursor;
        Ok(self.next_event_seq)
    }

    /// 记录一条本地离线事件并分配单调 `seq`。
    pub fn record_event(
        &mut self,
        kind: impl Into<String>,
        payload: Value,
        timestamp_ms: u64,
    ) -> Result<NodeEvent, StarNodeError> {
        let kind = kind.into();
        validate_non_empty_text(&kind, "event.kind", MAX_EVENT_KIND_LEN)?;
        validate_json_size(&payload, "event.payload", MAX_NODE_PAYLOAD_BYTES)?;
        if self.offline_events.len() >= self.max_offline_events {
            return Err(StarNodeError::CapacityExceeded(format!(
                "edge offline event buffer limit ({}) reached",
                self.max_offline_events
            )));
        }
        let seq = self.next_event_seq;
        let next = seq.checked_add(1).ok_or_else(|| {
            StarNodeError::CapacityExceeded("edge event sequence overflow".to_string())
        })?;
        let evt = NodeEvent {
            seq,
            kind,
            payload,
            timestamp_ms: if timestamp_ms == 0 {
                now_unix_ms()
            } else {
                timestamp_ms
            },
        };
        self.next_event_seq = next;
        self.offline_events.push_back(evt.clone());
        Ok(evt)
    }

    /// 取出下一批待补发的事件（不立即移除，等待 Hub 确认后由 `ack_events_up_to` 裁剪）。
    #[must_use]
    pub fn peek_event_batch(&self, max_batch: usize) -> Vec<NodeEvent> {
        let limit = max_batch.clamp(1, MAX_EVENT_BATCH_SIZE);
        self.offline_events.iter().take(limit).cloned().collect()
    }

    /// 按 Hub 确认的 `acked_seq` 裁剪本地已确认事件，返回裁剪条数。
    pub fn ack_events_up_to(&mut self, acked_seq: u64) -> usize {
        let mut removed = 0usize;
        while let Some(front) = self.offline_events.front() {
            if front.seq <= acked_seq {
                let _ = self.offline_events.pop_front();
                removed += 1;
            } else {
                break;
            }
        }
        removed
    }

    /// 边缘侧按 `command_id` 幂等执行：命中缓存直接返回原结果，避免重复执行副作用。
    pub fn execute_command_idempotent<F>(&mut self, cmd: &NodeCommand, exec: F) -> NodeCommandResult
    where
        F: FnOnce(&NodeCommand) -> NodeCommandResult,
    {
        if let Some(cached) = self.executed_results.get(&cmd.command_id) {
            return cached.clone();
        }
        let mut result = exec(cmd);
        result.command_id.clone_from(&cmd.command_id);
        if self.executed_results.len() >= self.max_executed_cache {
            if let Some(evicted) = self.executed_order.pop_front() {
                self.executed_results.remove(&evicted);
            }
        }
        self.executed_order.push_back(cmd.command_id.clone());
        self.executed_results
            .insert(cmd.command_id.clone(), result.clone());
        result
    }
}

/// 当前 UNIX 毫秒时间戳。
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn validate_identifier(raw: &str, field: &str, max_len: usize) -> Result<(), StarNodeError> {
    if raw.is_empty() || raw.len() > max_len {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} must be 1..={max_len} bytes"
        )));
    }
    if raw == "." || raw == ".." {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} must not be `.` or `..`"
        )));
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@'))
    {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} contains forbidden characters"
        )));
    }
    Ok(())
}

fn validate_non_empty_text(raw: &str, field: &str, max_len: usize) -> Result<(), StarNodeError> {
    if raw.trim().is_empty() || raw.len() > max_len {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} must be non-empty and <= {max_len} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} contains control characters"
        )));
    }
    Ok(())
}

fn validate_json_size(value: &Value, field: &str, max_bytes: usize) -> Result<(), StarNodeError> {
    let encoded = serde_json::to_vec(value).map_err(|err| {
        StarNodeError::InvalidInput(format!("{field} failed JSON serialization: {err}"))
    })?;
    if encoded.len() > max_bytes {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} size {} exceeds limit {max_bytes} bytes",
            encoded.len()
        )));
    }
    Ok(())
}

fn validate_optional_text(raw: &str, field: &str, max_len: usize) -> Result<(), StarNodeError> {
    if raw.len() > max_len {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} exceeds max length {max_len}"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StarNodeError::InvalidInput(format!(
            "{field} contains control characters"
        )));
    }
    Ok(())
}

fn validate_labels(labels: &BTreeMap<String, String>) -> Result<(), StarNodeError> {
    if labels.len() > MAX_LABELS_COUNT {
        return Err(StarNodeError::InvalidInput(format!(
            "labels count {} exceeds limit {MAX_LABELS_COUNT}",
            labels.len()
        )));
    }
    for (k, v) in labels {
        validate_identifier(k, "label key", MAX_LABEL_KEY_LEN)?;
        validate_optional_text(v, "label value", MAX_LABEL_VALUE_LEN)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn register_heartbeat_and_stale_status() {
        let hub = StarNodeHub::new(StarNodeHubConfig {
            lease_timeout_ms: 1_000,
            ..StarNodeHubConfig::default()
        });
        let rec = hub
            .register_node(
                NodeRegisterRequest {
                    node_id: "edge-1".to_string(),
                    hostname: "worker-01".to_string(),
                    version: "0.1.0".to_string(),
                    labels: BTreeMap::from([("zone".to_string(), "us-east".to_string())]),
                },
                10_000,
            )
            .expect("register");
        assert_eq!(rec.status, NodeStatus::Online);
        assert_eq!(hub.list_nodes(10_500)[0].status, NodeStatus::Online);
        assert_eq!(hub.list_nodes(11_500)[0].status, NodeStatus::Stale);

        let renewed = hub
            .heartbeat("edge-1", NodeHeartbeatRequest::default(), 12_000)
            .expect("heartbeat");
        assert_eq!(renewed.status, NodeStatus::Online);
    }

    #[test]
    fn rejects_un_dispatched_command_result_and_deduplicates_valid_ones() {
        let hub = StarNodeHub::default();
        hub.register_node(
            NodeRegisterRequest {
                node_id: "edge-1".to_string(),
                hostname: "host-a".to_string(),
                version: "1.0".to_string(),
                labels: BTreeMap::new(),
            },
            100,
        )
        .expect("register");

        let forged = hub.record_command_result(
            "edge-1",
            NodeCommandResult {
                command_id: "forged-cmd".to_string(),
                ok: true,
                output: json!({"pwn": true}),
                error: None,
                completed_at_ms: 101,
            },
            101,
        );
        assert!(matches!(forged, Err(StarNodeError::NotFound(_))));

        let enq1 = hub
            .enqueue_command(
                "edge-1",
                NodeCommand {
                    command_id: "cmd-1".to_string(),
                    kind: "ping".to_string(),
                    payload: json!({}),
                    issued_at_ms: 102,
                },
                102,
            )
            .expect("enqueue");
        assert!(!enq1.duplicate);

        let enq2 = hub
            .enqueue_command(
                "edge-1",
                NodeCommand {
                    command_id: "cmd-1".to_string(),
                    kind: "ping".to_string(),
                    payload: json!({}),
                    issued_at_ms: 103,
                },
                103,
            )
            .expect("enqueue dup");
        assert!(enq2.duplicate);

        let polled = hub.poll_commands("edge-1", 10).expect("poll");
        assert_eq!(polled.len(), 1);

        let res1 = hub
            .record_command_result(
                "edge-1",
                NodeCommandResult {
                    command_id: "cmd-1".to_string(),
                    ok: true,
                    output: json!({"pong": true}),
                    error: None,
                    completed_at_ms: 104,
                },
                104,
            )
            .expect("record result");
        assert!(!res1.duplicate);

        let res2 = hub
            .record_command_result(
                "edge-1",
                NodeCommandResult {
                    command_id: "cmd-1".to_string(),
                    ok: false,
                    output: json!({"tampered": true}),
                    error: Some("ignored".to_string()),
                    completed_at_ms: 105,
                },
                105,
            )
            .expect("duplicate result");
        assert!(res2.duplicate);
        let stored = hub.get_command_result("edge-1", "cmd-1").expect("get");
        assert!(stored.ok);
    }

    #[test]
    fn monotonic_seq_gap_fail_closed_and_cold_start_sync() {
        let hub = StarNodeHub::default();
        hub.register_node(
            NodeRegisterRequest {
                node_id: "edge-1".to_string(),
                hostname: "host-a".to_string(),
                version: "1.0".to_string(),
                labels: BTreeMap::new(),
            },
            100,
        )
        .expect("register");

        let ack = hub
            .ingest_events(
                "edge-1",
                vec![
                    NodeEvent {
                        seq: 1,
                        kind: "metric".to_string(),
                        payload: json!({"v": 1}),
                        timestamp_ms: 101,
                    },
                    NodeEvent {
                        seq: 3,
                        kind: "metric".to_string(),
                        payload: json!({"v": 3}),
                        timestamp_ms: 102,
                    },
                ],
                102,
            )
            .expect("ingest");
        assert_eq!(ack.acked_seq, 1);
        assert_eq!(ack.accepted, 1);
        assert!(ack.gap_detected);
        assert_eq!(ack.expected_seq, Some(2));
        assert_eq!(ack.received_seq, Some(3));

        let mut edge = EdgeNodeState::new("edge-1").expect("edge");
        assert_eq!(edge.sync_cursor_on_cold_start(ack.acked_seq).unwrap(), 2);
        let next_evt = edge.record_event("metric", json!({"v": 2}), 103).unwrap();
        assert_eq!(next_evt.seq, 2);
    }

    #[test]
    fn identifier_rejects_uri_metacharacters_and_edge_idempotency_avoids_reexecution() {
        for bad in ["a?b=1", "a#frag", "a%20b", ".", "..", "节点"] {
            assert!(
                EdgeNodeState::new(bad).is_err(),
                "identifier `{bad}` should be rejected"
            );
        }

        let mut edge = EdgeNodeState::new("edge-idem-1").expect("valid id");
        let cmd = NodeCommand {
            command_id: "cmd-once".to_string(),
            kind: "ping".to_string(),
            payload: json!({}),
            issued_at_ms: 10,
        };
        let mut runs = 0usize;
        let r1 = edge.execute_command_idempotent(&cmd, |c| {
            runs += 1;
            NodeCommandResult {
                command_id: c.command_id.clone(),
                ok: true,
                output: json!({ "run": runs }),
                error: None,
                completed_at_ms: 11,
            }
        });
        let r2 = edge.execute_command_idempotent(&cmd, |c| {
            runs += 1;
            NodeCommandResult {
                command_id: c.command_id.clone(),
                ok: false,
                output: json!({ "run": runs }),
                error: Some("should not run".to_string()),
                completed_at_ms: 12,
            }
        });
        assert_eq!(runs, 1);
        assert_eq!(r1, r2);

        // 验证 Hub 重启后离线事件重基线
        edge.sync_cursor_on_cold_start(300).expect("advance");
        let e1 = edge.record_event("metric", json!({"n": 1}), 20).expect("e1");
        let e2 = edge.record_event("metric", json!({"n": 2}), 21).expect("e2");
        assert_eq!((e1.seq, e2.seq), (301, 302));

        let next = edge.rebaseline_after_hub_reset(0).expect("rebaseline");
        assert_eq!(next, 3);
        let batch = edge.peek_event_batch(10);
        assert_eq!(batch.len(), 2);
        assert_eq!((batch[0].seq, batch[1].seq), (1, 2));
    }
}

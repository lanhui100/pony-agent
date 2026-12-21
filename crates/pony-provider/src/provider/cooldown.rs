use crate::config::ResolvedProviderSelection;
use std::time::Duration;

pub(super) const COOLDOWN_DEFAULT_MS: u64 = 60_000;
/// 冷却窗口硬上界（C3-P5）：覆盖 Kimi 5 小时窗口，同时防止异常头把 provider 永久冻结。
pub(super) const COOLDOWN_MAX_MS: u64 = 6 * 60 * 60 * 1_000;

pub(super) const COOLDOWN_REGISTRY_CAPACITY: usize = 64;
/// 会话级故障转移粘性 TTL（10 分钟滑动窗口，> 5 分钟 KV Cache TTL）：
/// 活跃会话在故障转移到备用模型后持续钉住该模型，避免 60s 冷却一过立即回切主模型触发乒乓、击穿 KV Cache；
/// 空闲超过 10 分钟后 KV Cache 已自然过期，自动失效回归主模型。
pub(super) const SESSION_AFFINITY_TTL_MS: u64 = 10 * 60 * 1_000;
pub(super) const SESSION_AFFINITY_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
struct SessionFailoverAffinity {
    target: ResolvedProviderSelection,
    expires_at_unix_ms: u64,
}

/// 单条 provider 冷却记录（纯内存态，无 wire 语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCooldownEntry {
    pub until_unix_ms: u64,
    /// `retry::classify_error_class` 的返回值（`rate_limited` / `quota`）。
    pub class: &'static str,
    pub retry_after_s: Option<u64>,
}

/// 进程级冷却注册表（`ProviderManager` 每轮新建且只含 config ⇒ 冷却必须脱离实例存活）。
/// 锁只用于 get/insert/evict，**绝不**持锁跨 HTTP/`block_on`/sleep（C3-P4）；
/// poison 恢复沿用既有写法 `lock().unwrap_or_else(|e| e.into_inner())`。
#[derive(Debug)]
pub struct ProviderCooldownRegistry {
    entries: std::sync::Mutex<std::collections::HashMap<String, ProviderCooldownEntry>>,
    session_affinities:
        std::sync::Mutex<std::collections::HashMap<String, SessionFailoverAffinity>>,
}

impl Default for ProviderCooldownRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderCooldownRegistry {
    /// 构造独立的实例作用域冷却注册表（P0-1：供多 `HostControlPlane` 隔离持有）。
    pub fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(std::collections::HashMap::new()),
            session_affinities: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn global() -> &'static Self {
        static REGISTRY: std::sync::OnceLock<ProviderCooldownRegistry> = std::sync::OnceLock::new();
        REGISTRY.get_or_init(Self::new)
    }

    /// 剩余冷却时长；已到期即淘汰并返回 `None`。
    pub fn remaining(&self, key: &str) -> Option<Duration> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.get(key)?;
        let now = now_unix_ms();
        if entry.until_unix_ms <= now {
            guard.remove(key);
            return None;
        }
        Some(Duration::from_millis(entry.until_unix_ms - now))
    }

    /// 冷却条目的类别（供冷却失败文案取 `class`）。
    pub fn class_for(&self, key: &str) -> Option<&'static str> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(key).map(|entry| entry.class)
    }

    /// 登记/覆盖冷却；写入前淘汰过期条目，容量超限按最早到期淘汰。
    pub fn enter(&self, key: &str, entry: ProviderCooldownEntry) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = now_unix_ms();
        guard.retain(|_, entry| entry.until_unix_ms > now);
        if guard.len() >= COOLDOWN_REGISTRY_CAPACITY && !guard.contains_key(key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.until_unix_ms)
                .map(|(key, _)| key.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key.to_string(), entry);
    }

    /// 显式解除冷却（恢复开关/测试复位）。
    pub fn clear(&self, key: &str) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(key);
    }

    /// PA-172 §5 R2：清空全表并返回被清条目数（进程级冷却复位入口的注册表侧实现）。
    pub fn clear_all(&self) -> usize {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleared = guard.len();
        guard.clear();
        drop(guard);
        let mut aff = self
            .session_affinities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        aff.clear();
        cleared
    }

    /// 登记或刷新会话级故障转移粘性钉住（默认 10 分钟滑动 TTL）。
    pub fn pin_session_failover(
        &self,
        prompt_cache_key: &str,
        primary: &ResolvedProviderSelection,
        target: &ResolvedProviderSelection,
    ) {
        self.pin_session_failover_with_ttl(
            prompt_cache_key,
            primary,
            target,
            SESSION_AFFINITY_TTL_MS,
        );
    }

    /// 以显式 TTL 登记/刷新会话级故障转移粘性钉住（便于单测确定性验证过期回收）。
    pub fn pin_session_failover_with_ttl(
        &self,
        prompt_cache_key: &str,
        primary: &ResolvedProviderSelection,
        target: &ResolvedProviderSelection,
        ttl_ms: u64,
    ) {
        let key = session_affinity_key(prompt_cache_key, primary);
        let now = now_unix_ms();
        let entry = SessionFailoverAffinity {
            target: target.clone(),
            expires_at_unix_ms: now.saturating_add(ttl_ms),
        };
        let mut guard = self
            .session_affinities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|_, v| v.expires_at_unix_ms > now);
        if guard.len() >= SESSION_AFFINITY_CAPACITY && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.expires_at_unix_ms)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, entry);
    }

    /// 查询当前会话是否存在仍有效、仍在当前 failover 链内且自身未冷却的粘性目标。
    /// 若已过期或已不在链内，顺手淘汰并返回 `None`；若用户显式切换了主模型，因 `primary` 键变化自动失效。
    pub fn pinned_session_failover(
        &self,
        prompt_cache_key: &str,
        primary: &ResolvedProviderSelection,
        chain: Option<&ProviderFailoverChain>,
    ) -> Option<ResolvedProviderSelection> {
        let Some(chain) = chain.filter(|c| !c.is_empty()) else {
            self.clear_session_failover(prompt_cache_key, primary);
            return None;
        };
        let key = session_affinity_key(prompt_cache_key, primary);
        let now = now_unix_ms();
        let candidate = {
            let mut guard = self
                .session_affinities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = guard.get(&key) else {
                return None;
            };
            if entry.expires_at_unix_ms <= now {
                guard.remove(&key);
                return None;
            }
            entry.target.clone()
        };
        let target_key = cooldown_key_for(&candidate);
        let in_chain = chain
            .selections
            .iter()
            .find(|sel| cooldown_key_for(sel) == target_key)
            .cloned();
        let Some(fresh_target) = in_chain else {
            self.clear_session_failover(prompt_cache_key, primary);
            return None;
        };
        if self.remaining(&target_key).is_some() {
            return None;
        }
        Some(fresh_target)
    }

    /// 清除指定会话在当前主模型下的粘性钉住。
    pub fn clear_session_failover(
        &self,
        prompt_cache_key: &str,
        primary: &ResolvedProviderSelection,
    ) {
        let key = session_affinity_key(prompt_cache_key, primary);
        let mut guard = self
            .session_affinities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&key);
    }
}

fn session_affinity_key(prompt_cache_key: &str, primary: &ResolvedProviderSelection) -> String {
    format!(
        "{}||{}",
        escape_cooldown_segment(prompt_cache_key.trim()),
        cooldown_key_for(primary)
    )
}

/// PA-172 §5 R2（遗留 #4）：冷却复位**生产入口**——清空进程级全表并返回被清条目数。
///
/// 唯一生产调用点是显式 `/clear` 命令分支（`bin/tui.rs`），**不得**挂进
/// `reset_session_scope`（该函数有 6 个调用点，会让一个会话的 /resume 清掉进程级冷却表、
/// 把别的会话正在冷却的上游重新点燃）。
pub fn reset_global_cooldowns() -> usize {
    let cleared = ProviderCooldownRegistry::global().clear_all();
    // nfr-baseline-wave68 `wave68_logging_events`：复位必须可见（不静默改全局状态）。
    pony_observability::otel::log::log_json_with_fields(
        "info",
        "provider_cooldown_reset",
        None,
        &[
            ("cleared_entries", serde_json::json!(cleared)),
            ("scope", serde_json::json!("clear")),
        ],
    );
    cleared
}

/// PA-172 §5 R1（遗留 #3）：可执行的锁中毒锚点（**仅 debug 构建可见**的测试钩子）。
///
/// 冷却注册表的 4 处 `lock().unwrap_or_else(std::sync::PoisonError::into_inner)` **保持**
/// fail-open（契约声明：临界区仅 `HashMap` get/insert/retain/remove，poison 后继续可接受；
/// fail-closed 会让一次历史 panic 永久冻结该 provider）。本钩子制造 poisoned Mutex，
/// 供锚点用例断言 `enter`/`remaining`/`clear` 仍可用。
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn poison_registry_for_test() {
    let registry = ProviderCooldownRegistry::global();
    let _ = std::thread::spawn(move || {
        let _guard = registry
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        panic!("PA-172 R1: poison provider cooldown registry for test");
    })
    .join();
}

/// PA-172 §5 R3：单段转义（**单射**，D69-12）。
///
/// 顺序冻结：`%` → `%25` **先**、`|` → `%7C` **后**（否则 `%7C` 字面量会与真 `|` 碰撞），
/// 空段 → `~empty~`（否决 `-` 作占位：与字面 `-` 不可区分）。
pub(super) fn escape_cooldown_segment(segment: &str) -> String {
    if segment.is_empty() {
        return "~empty~".to_string();
    }
    segment.replace('%', "%25").replace('|', "%7C")
}

/// PA-172 §5 R3：`base_url` 归一——去尾斜杠 + scheme/host 小写化（path 保持原样）。
///
/// host 大小写不敏感（`http://API.Example.com/v1` 与 `http://api.example.com/v1` 同键，
/// 否则冷却可被纯大小写改动绕过）；path 区分大小写（`/V1` ≠ `/v1`），故只小写
/// scheme + authority，path 原样保留。
pub(super) fn normalize_cooldown_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    match trimmed.find("://") {
        Some(scheme_end) => {
            let scheme = trimmed[..scheme_end].to_ascii_lowercase();
            let rest = &trimmed[scheme_end + 3..];
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = rest[..authority_end].to_ascii_lowercase();
            format!("{scheme}://{authority}{}", &rest[authority_end..])
        }
        None => trimmed.to_string(),
    }
}

/// PA-172 §5 R3：冷却键（四段各自单射转义）。
///
/// 段序冻结：`requested_name|provider_name|model|base_url`——第四段含 base_url 防跨
/// endpoint 误杀（D68-7）；`base_url` 先按 [`normalize_cooldown_base_url`] 归一。
pub fn cooldown_key_for(selection: &ResolvedProviderSelection) -> String {
    format!(
        "{}|{}|{}|{}",
        escape_cooldown_segment(&selection.requested_name),
        escape_cooldown_segment(&selection.provider_name),
        escape_cooldown_segment(&selection.model),
        escape_cooldown_segment(&normalize_cooldown_base_url(&selection.base_url))
    )
}

pub(super) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ── PA-172 §3：跨 provider 有界故障转移（换手） ──────────────────────────────────

/// F-a：最多 2 次换手（候选链最多尝试 3 个 provider：主 + 2）。
pub const MAX_FAILOVER_HOPS: usize = 2;

/// F-c：换手预算（毫秒），**逐 attempt 的 deadline**（不是"换手前查一次"的闸门）。
///
/// 冻结同步路径最坏 wall-clock 上界：`requestTimeoutMs × decisionMaxAttempts +
/// backoff_upper(7.5s) + FAILOVER_BUDGET_MS`，默认值 = `45s×5 + 7.5s + 120s = 352.5s`。
pub const FAILOVER_BUDGET_MS: u64 = 120_000;

/// PA-174 B2：预算耗尽时**唯一允许**的合成错误文案（仅当一次 HTTP 都没发出时使用）。
///
/// 该文案不得出现在「有真实失败」的终态错误里（真实错误优先），因此它同时是
/// `record_provider_error` 的排除标记。
pub(super) const FAILOVER_BUDGET_EXHAUSTED_MSG: &str =
    "failover budget exhausted before attempt; remaining=0ms; no request sent";

/// PA-172 §3.1：显式有序候选链（`ProviderManager::new` 时为空 ⇒ 换手关闭）。
///
/// `new` 截断到 [`MAX_FAILOVER_HOPS`]：即使装配侧给了更长的链（`providers.json` 上限 8），
/// 单次调用最多只尝试 2 个候选。
#[derive(Debug, Clone, Default)]
pub struct ProviderFailoverChain {
    pub selections: Vec<ResolvedProviderSelection>,
}

impl ProviderFailoverChain {
    pub fn new(selections: Vec<ResolvedProviderSelection>) -> Self {
        let mut selections = selections;
        selections.truncate(MAX_FAILOVER_HOPS);
        Self { selections }
    }

    pub fn is_empty(&self) -> bool {
        self.selections.is_empty()
    }
}

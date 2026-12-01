//! P1-C：有界热会话内存 LRU 闲置换出缓存（`SessionLruCache`）。
//!
//! 防止多会话高并发长跑进程内存无限增长：
//! - 双维度硬上限：最大条目数（`max_entries`）+ 最大估算字节数（`max_total_bytes`）；
//! - 闲置 TTL 换出：`evict_idle(now_ms)` 或访问惰性检查自动淘汰长期未访问会话；
//! - 单锁实现、`PoisonError::into_inner` 恢复，绝不产生跨锁死锁。

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// 默认最多驻留 64 个热会话。
pub const DEFAULT_SESSION_LRU_MAX_ENTRIES: usize = 64;
/// 默认热会话缓存总字节上限：32 MiB。
pub const DEFAULT_SESSION_LRU_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 默认闲置换出 TTL：15 分钟。
pub const DEFAULT_SESSION_LRU_IDLE_TTL_MS: u64 = 15 * 60 * 1_000;

/// LRU 缓存配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLruConfig {
    pub max_entries: usize,
    pub max_total_bytes: usize,
    pub idle_ttl_ms: u64,
}

impl Default for SessionLruConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_SESSION_LRU_MAX_ENTRIES,
            max_total_bytes: DEFAULT_SESSION_LRU_MAX_BYTES,
            idle_ttl_ms: DEFAULT_SESSION_LRU_IDLE_TTL_MS,
        }
    }
}

/// 缓存运行统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionLruStats {
    pub entries: usize,
    pub total_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

struct CacheEntry<V> {
    value: V,
    approx_bytes: usize,
    last_access_ms: u64,
    access_seq: u64,
}

struct LruInner<V> {
    config: SessionLruConfig,
    entries: HashMap<String, CacheEntry<V>>,
    total_bytes: usize,
    next_seq: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<V> LruInner<V> {
    fn is_expired(&self, entry: &CacheEntry<V>, now_ms: u64) -> bool {
        self.config.idle_ttl_ms > 0
            && now_ms.saturating_sub(entry.last_access_ms) >= self.config.idle_ttl_ms
    }

    fn evict_lru_one(&mut self) -> Option<String> {
        // 严格按单调递增 access_seq 决定 LRU 淘汰序，不受系统壁钟回拨影响。
        let victim = self
            .entries
            .iter()
            .min_by_key(|(_, e)| e.access_seq)
            .map(|(k, _)| k.clone())?;
        if let Some(removed) = self.entries.remove(&victim) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            self.evictions = self.evictions.saturating_add(1);
        }
        Some(victim)
    }

    fn evict_idle_locked(&mut self, now_ms: u64) -> Vec<String> {
        if self.config.idle_ttl_ms == 0 {
            return Vec::new();
        }
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| self.is_expired(e, now_ms))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &expired {
            if let Some(removed) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        expired
    }
}

/// 线程安全、双维度有界的热会话 LRU 闲置换出缓存。
pub struct SessionLruCache<V> {
    inner: Mutex<LruInner<V>>,
}

impl<V> Default for SessionLruCache<V> {
    fn default() -> Self {
        Self::new(SessionLruConfig::default())
    }
}

impl<V> std::fmt::Debug for SessionLruCache<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.stats();
        f.debug_struct("SessionLruCache")
            .field("entries", &s.entries)
            .field("total_bytes", &s.total_bytes)
            .field("evictions", &s.evictions)
            .finish()
    }
}

impl<V> SessionLruCache<V> {
    pub fn new(config: SessionLruConfig) -> Self {
        Self {
            inner: Mutex::new(LruInner {
                config: SessionLruConfig {
                    max_entries: config.max_entries.max(1),
                    max_total_bytes: config.max_total_bytes.max(1),
                    idle_ttl_ms: config.idle_ttl_ms,
                },
                entries: HashMap::new(),
                total_bytes: 0,
                next_seq: 1,
                hits: 0,
                misses: 0,
                evictions: 0,
            }),
        }
    }

    /// 写入或更新热会话；若单条字节数超过 `max_total_bytes` 则跳过缓存（不误杀其他热项）。
    /// 返回本次被换出的 `session_id` 列表。
    pub fn put(&self, key: impl Into<String>, value: V, approx_bytes: usize, now_ms: u64) -> Vec<String> {
        let key = key.into();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut evicted = inner.evict_idle_locked(now_ms);

        // 先移除旧值（如果存在），更新计数。
        let had_prev = if let Some(prev) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.approx_bytes);
            true
        } else {
            false
        };

        // 单条体积超过总预算时不入缓存（避免清空全部热会话）；若移除了旧值则记入换出统计。
        if approx_bytes > inner.config.max_total_bytes {
            if had_prev {
                inner.evictions = inner.evictions.saturating_add(1);
                evicted.push(key);
            }
            return evicted;
        }

        while inner.entries.len() >= inner.config.max_entries
            || inner.total_bytes.saturating_add(approx_bytes) > inner.config.max_total_bytes
        {
            match inner.evict_lru_one() {
                Some(victim) => evicted.push(victim),
                None => break,
            }
        }

        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1).max(1);
        inner.total_bytes = inner.total_bytes.saturating_add(approx_bytes);
        inner.entries.insert(
            key,
            CacheEntry {
                value,
                approx_bytes,
                last_access_ms: now_ms,
                access_seq: seq,
            },
        );
        evicted
    }

    /// 显式按当前时钟换出所有已达 `idle_ttl_ms` 的闲置会话，返回被换出的 `session_id` 列表。
    pub fn evict_idle(&self, now_ms: u64) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.evict_idle_locked(now_ms)
    }

    /// 主动移除指定会话（例如 `delete_session`）。
    pub fn remove(&self, key: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(removed) = inner.entries.remove(key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(removed.approx_bytes);
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total_bytes
    }

    pub fn stats(&self) -> SessionLruStats {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        SessionLruStats {
            entries: inner.entries.len(),
            total_bytes: inner.total_bytes,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }
}

impl<V: Clone> SessionLruCache<V> {
    /// 读取热会话：命中时刷新最近访问时间与序；若已超 `idle_ttl_ms` 则惰性换出并返回 `None`。
    pub fn get(&self, key: &str, now_ms: u64) -> Option<V> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = inner
            .entries
            .get(key)
            .map(|e| inner.is_expired(e, now_ms))
            .unwrap_or(false);
        if expired {
            if let Some(removed) = inner.entries.remove(key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.approx_bytes);
                inner.evictions = inner.evictions.saturating_add(1);
            }
            inner.misses = inner.misses.saturating_add(1);
            return None;
        }
        let seq = inner.next_seq;
        let cloned = if let Some(entry) = inner.entries.get_mut(key) {
            entry.last_access_ms = now_ms;
            entry.access_seq = seq;
            Some(entry.value.clone())
        } else {
            None
        };
        if let Some(val) = cloned {
            inner.next_seq = seq.wrapping_add(1).max(1);
            inner.hits = inner.hits.saturating_add(1);
            Some(val)
        } else {
            inner.misses = inner.misses.saturating_add(1);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_by_entry_cap_byte_cap_and_idle_ttl() {
        let cache = SessionLruCache::new(SessionLruConfig {
            max_entries: 2,
            max_total_bytes: 200,
            idle_ttl_ms: 1_000,
        });

        assert!(cache.put("s1", "v1".to_string(), 80, 100).is_empty());
        assert!(cache.put("s2", "v2".to_string(), 80, 200).is_empty());
        // 访问 s1 使其变为最近活跃，s2 变为最久未用
        assert_eq!(cache.get("s1", 250).as_deref(), Some("v1"));

        // 写入 s3（条目上限=2），应精准换出 s2
        let evicted = cache.put("s3", "v3".to_string(), 80, 300);
        assert_eq!(evicted, vec!["s2".to_string()]);
        assert!(cache.get("s2", 310).is_none());
        assert_eq!(cache.get("s1", 310).as_deref(), Some("v1"));
        assert_eq!(cache.total_bytes(), 160);

        // 超大单条（>200B）不入缓存且不误杀 s1/s3
        let evicted_huge = cache.put("huge", "big".to_string(), 500, 320);
        assert!(evicted_huge.is_empty());
        assert_eq!(cache.len(), 2);

        // 到达 idle_ttl_ms 后自动换出
        let idle = cache.evict_idle(2_000);
        assert_eq!(idle.len(), 2);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn byte_budget_evicts_multiple_and_clock_rollback_preserves_lru_order() {
        let cache = SessionLruCache::new(SessionLruConfig {
            max_entries: 10,
            max_total_bytes: 200,
            idle_ttl_ms: 10_000,
        });

        // 1. 壁钟回拨（s1@t=1000 seq=1, s2@t=900 seq=2）：s1 仍是最久未用，不得误杀热项 s2
        cache.put("s1", "v1".to_string(), 80, 1_000);
        cache.put("s2", "v2".to_string(), 80, 900);
        // 写入 150B 触发按字节预算连续淘汰，先淘汰 s1 再淘汰 s2
        let evicted = cache.put("s3", "v3".to_string(), 150, 950);
        assert_eq!(evicted, vec!["s1".to_string(), "s2".to_string()]);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 150);

        // 2. 同名更新为超大载荷时，旧项被移除且计入 evictions 与返回值
        let evicted_huge = cache.put("s3", "huge".to_string(), 500, 960);
        assert_eq!(evicted_huge, vec!["s3".to_string()]);
        assert!(cache.is_empty());
        assert_eq!(cache.stats().evictions, 3);
    }
}

//! P1-C 基础设施验收测试：
//! 1. `StoragePort` + `LocalBlobStore` 大对象外置分离、SHA-256 完整性校验、路径穿越拦截与跨控制面隔离；
//! 2. `SessionLruCache` 双维度（条目数 + 字节数）淘汰、闲置 TTL 换出与 `delete_session` 联动清理。

use std::sync::Arc;

use pony_agent_core::agent::control_plane::{DeleteSessionCommand, HostControlPlaneBuilder};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::session_lru::SessionLruConfig;
use pony_agent_core::agent::storage_port::{
    externalize_text, resolve_text, CompositeStoragePort, ExternalizedPayload,
};

#[test]
fn p1_c_storage_port_local_fs_externalizes_large_payloads_and_isolates_instances() {
    let dir = std::env::temp_dir().join(format!("pony-p1c-blobs-{}", uuid::Uuid::new_v4()));
    let fs_port = Arc::new(CompositeStoragePort::local_fs(&dir));

    let plane_fs = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .storage_port(fs_port)
        .build();
    let plane_mem = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build();

    assert_eq!(plane_fs.storage_port().backend_kind(), "local_fs");
    assert_eq!(plane_mem.storage_port().backend_kind(), "in_memory");

    // 1. 大工具输出（>128B）自动外置到 LocalBlobStore，并在另一实例中不可见
    let huge_output = "tool-output-".repeat(40);
    let ext = externalize_text(
        plane_fs.storage_port().blobs(),
        &huge_output,
        128,
        "text/plain",
    )
    .expect("externalize");
    let sha = match &ext {
        ExternalizedPayload::External { blob } => blob.sha256.clone(),
        ExternalizedPayload::Inline { .. } => panic!("must externalize >128B"),
    };
    assert_eq!(
        resolve_text(plane_fs.storage_port().blobs(), &ext).expect("resolve fs"),
        huge_output
    );
    assert!(
        !plane_mem
            .storage_port()
            .blobs()
            .exists(&sha)
            .expect("mem exists"),
        "two control planes must not share blob storage"
    );

    // 2. 路径穿越键必须被拒绝
    assert!(plane_fs.storage_port().blobs().get("../secret").is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p1_c_session_lru_cache_evicts_by_budget_and_cleans_up_on_delete_session() {
    let plane = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .session_cache_config(SessionLruConfig {
            max_entries: 2,
            max_total_bytes: 512,
            idle_ttl_ms: 5_000,
        })
        .build();

    plane
        .storage_port()
        .sessions()
        .save_snapshot_json("s-keep", r#"{"ok":true}"#)
        .expect("save snapshot");
    plane.session_cache().put("s-old", "snap-old".to_string(), 200, 100);
    plane.session_cache().put("s-keep", "snap-keep".to_string(), 200, 200);
    // 写入第 3 条触发 LRU 换出最旧的 s-old
    let evicted = plane.session_cache().put("s-new", "snap-new".to_string(), 200, 300);
    assert_eq!(evicted, vec!["s-old".to_string()]);
    assert_eq!(plane.session_cache().len(), 2);

    // delete_session 同时清理 session_cache 与 storage_port 快照
    plane.delete_session(DeleteSessionCommand {
        session_id: "s-keep".to_string(),
    });
    assert!(plane.session_cache().get("s-keep", 350).is_none());
    assert!(
        plane
            .storage_port()
            .sessions()
            .load_snapshot_json("s-keep")
            .expect("load after delete")
            .is_none()
    );
}


#[test]
fn p1_3_sqlite_single_writer_blob_externalization_and_idle_eviction_roundtrip() {
    use pony_storage::session_lru::SessionLruConfig;
    use pony_storage::storage_port::{CompositeStoragePort, ExternalizedPayload};

    let dir = std::env::temp_dir().join(format!(
        "pony-p1-3-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let port = std::sync::Arc::new(
        CompositeStoragePort::local_sqlite(dir.join("snapshots.db"), dir.join("blobs"))
            .expect("open local sqlite storage port"),
    );
    let plane = std::sync::Arc::new(
        HostControlPlaneBuilder::new()
            .storage_port(port)
            .session_cache_config(SessionLruConfig {
                max_entries: 32,
                max_total_bytes: 1024 * 1024,
                idle_ttl_ms: 5_000,
            })
            .build(),
    );

    let mut handles = Vec::new();
    for i in 0..20usize {
        let p = std::sync::Arc::clone(&plane);
        handles.push(std::thread::spawn(move || {
            for j in 0..10usize {
                let sid = format!("concurrent-{i}-{j}");
                p.save_tiered_session_snapshot(&sid, &format!(r#"{{"i":{i},"j":{j}}}"#), 1_000)
                    .expect("concurrent snapshot save must succeed");
            }
        }));
    }
    for h in handles {
        h.join().expect("worker join");
    }

    let evicted = plane.evict_idle_session_snapshots(10_000);
    assert!(!evicted.is_empty(), "超过 idle_ttl_ms 后应换出热会话");
    assert_eq!(plane.session_cache().len(), 0);

    let reloaded = plane
        .load_tiered_session_snapshot("concurrent-19-9", 10_500)
        .expect("reload snapshot")
        .expect("snapshot persisted in sqlite");
    assert_eq!(reloaded, r#"{"i":19,"j":9}"#);
    assert_eq!(plane.session_cache().len(), 1);

    let small = plane
        .externalize_tool_output("short output", "text/plain")
        .expect("inline small");
    assert!(matches!(small, ExternalizedPayload::Inline { .. }));

    let large_text = "x".repeat(24 * 1024);
    let external = plane
        .externalize_tool_output(&large_text, "text/plain")
        .expect("externalize large");
    assert!(matches!(external, ExternalizedPayload::External { .. }));
    assert_eq!(
        plane.resolve_tool_output(&external).expect("resolve blob"),
        large_text
    );

    // 4. 删除会话快照并清理热缓存后不再复活脏读
    assert!(plane
        .storage_port()
        .sessions()
        .delete_snapshot("concurrent-19-9")
        .expect("delete snapshot"));
    plane.session_cache().remove("concurrent-19-9");
    assert_eq!(
        plane
            .load_tiered_session_snapshot("concurrent-19-9", 11_000)
            .expect("load after delete"),
        None
    );

    drop(plane);
    let _ = std::fs::remove_dir_all(&dir);
}

use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};

// 每个用例独享临时目录（进程 id + 自增序号），Drop 时整目录删除（谁创建谁清理）。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "pony-update-test-{}-{seq}-{label}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("必须能创建测试临时目录");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn manifest_json(version: &str, platform: &str, asset: &str, sha256: &str, size: u64) -> String {
    json!({
        "schema": "pony-cli-manifest",
        "version": version,
        "generated_at": "2026-11-07T00:00:00Z",
        "platforms": {
            platform: { "asset": asset, "sha256": sha256, "size": size }
        }
    })
    .to_string()
}

fn asset_of<'a>(manifest: &'a CliManifest, platform: &str) -> &'a PlatformAsset {
    manifest
        .platforms
        .get(platform)
        .unwrap_or_else(|| panic!("清单必须含平台 {platform}"))
}

// ── C7-1：semver 解析与比较边界 ──────────────────────────────────────────

/// 合法写法：`X.Y.Z` / `vX.Y.Z` / `VX.Y.Z` 三者同解；非法写法一律 `None`。
#[test]
fn parse_semver_triple_accepts_v_prefix_and_rejects_malformed() {
    // Arrange / Act / Assert：三种合法写法。
    assert_eq!(
        parse_semver_triple("1.2.3"),
        Some((1, 2, 3)),
        "裸三元组必须解析成功"
    );
    assert_eq!(
        parse_semver_triple("v1.2.3"),
        Some((1, 2, 3)),
        "小写 v 前缀必须被剥离（历史 tui.rs 语义）"
    );
    assert_eq!(
        parse_semver_triple("V1.2.3"),
        Some((1, 2, 3)),
        "大写 V 前缀必须被剥离"
    );

    // 非法：段数不符、空串、非数字、负数段。
    for bad in ["1.2", "1.2.3.4", "", "a.b.c", "1.2.-3"] {
        assert_eq!(
            parse_semver_triple(bad),
            None,
            "非法版本 {bad:?} 必须解析为 None（不得猜测/补零）"
        );
    }
}

/// 严格大于判定：相等为 false、跨段比较正确、任一侧不可解析一律 false（fail-closed）。
#[test]
fn is_newer_semver_compares_triples_strictly() {
    assert!(
        is_newer_semver("0.1.184", "0.1.183"),
        "补丁号更高的版本必须判为新"
    );
    assert!(
        !is_newer_semver("0.1.183", "0.1.183"),
        "同版本必须判为不新"
    );
    assert!(
        is_newer_semver("0.2.0", "0.1.999"),
        "次版本更高时即使补丁号更低也必须判为新"
    );
    assert!(
        !is_newer_semver("bad", "0.1.0"),
        "候选版本不可解析时必须 fail-closed（判为不新，绝不放行更新）"
    );
    assert!(
        !is_newer_semver("0.1.0", "not-a-version"),
        "当前版本不可解析时必须 fail-closed"
    );
}

// ── C7-1：清单解析（含大写 hex 规范化） ─────────────────────────────────

/// 合法清单：schema/version/generated_at/platforms 逐字段落地；**大写 hex 规范化为小写**。
#[test]
fn parse_cli_manifest_accepts_valid_manifest_and_normalizes_uppercase_hex() {
    // Arrange：64 位 hex 的大写形式（契约 C1：大写视为合法并规范化为小写）。
    let lowercase_sha = sha256_hex(b"pony-cli-binary");
    let uppercase_sha = lowercase_sha.to_uppercase();
    assert_eq!(uppercase_sha.len(), 64, "测试输入必须是 64 位 hex");
    let raw = manifest_json(
        "0.1.184",
        "linux-x86_64",
        "pony-tui_0.1.184_linux-x86_64",
        &uppercase_sha,
        28_000_000,
    );

    // Act
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    // Assert
    assert_eq!(manifest.schema, "pony-cli-manifest");
    assert_eq!(manifest.version, "0.1.184");
    assert_eq!(
        manifest.generated_at.as_deref(),
        Some("2026-11-07T00:00:00Z")
    );
    assert_eq!(manifest.platforms.len(), 1);
    let asset = asset_of(&manifest, "linux-x86_64");
    assert_eq!(asset.asset, "pony-tui_0.1.184_linux-x86_64");
    assert_eq!(
        asset.sha256, lowercase_sha,
        "大写 hex 必须在解析期规范化为小写（下游比对与展示依赖此不变量）"
    );
    assert_eq!(asset.size, 28_000_000);
}

/// surface 字段：缺失（历史清单）放行；`cli` 通过；其他运行端取值（如 `desktop`）拒绝。
#[test]
fn parse_cli_manifest_validates_optional_surface_field() {
    let sha = sha256_hex(b"payload");
    let legacy = manifest_json(
        "0.1.184",
        "linux-x86_64",
        "pony-tui_0.1.184_linux-x86_64",
        &sha,
        1,
    );
    let legacy_manifest = parse_cli_manifest(&legacy).expect("无 surface 的历史清单必须兼容解析");
    assert_eq!(legacy_manifest.surface, None);

    let build = |surface: &str| {
        json!({
            "schema": "pony-cli-manifest",
            "surface": surface,
            "version": "0.1.184",
            "generated_at": "2026-11-07T00:00:00Z",
            "platforms": {
                "linux-x86_64": {
                    "asset": "pony-tui_0.1.184_linux-x86_64",
                    "sha256": &sha,
                    "size": 1
                }
            }
        })
        .to_string()
    };

    let manifest = parse_cli_manifest(&build("cli")).expect("surface=cli 必须解析成功");
    assert_eq!(manifest.surface.as_deref(), Some("cli"));

    assert!(
        matches!(
            parse_cli_manifest(&build("desktop")),
            Err(UpdateError::Manifest(_))
        ),
        "非 cli 的 surface 必须拒绝（防止把其他运行端清单误当 CLI 更新源）"
    );
}

/// 负向：schema 错 / sha 长度非 64 / sha 含非 hex / version 非 semver / platforms 为空
/// 一律 `Manifest` 错误（安全边界 C6-1：sha256 强制，无「跳过校验」开关）。
#[test]
fn parse_cli_manifest_rejects_bad_schema_sha_version_and_empty_platforms() {
    let good_sha = sha256_hex(b"payload");
    let base_version = "0.1.184";

    // ① schema 非 "pony-cli-manifest"
    let bad_schema = json!({
        "schema": "pony-desktop-manifest",
        "version": base_version,
        "platforms": { "linux-x86_64": {
            "asset": "a", "sha256": good_sha, "size": 1
        }}
    })
    .to_string();
    assert!(
        matches!(
            parse_cli_manifest(&bad_schema),
            Err(UpdateError::Manifest(_))
        ),
        "schema 不符必须为 Manifest 错误"
    );

    // ② sha256 长度 63（非 64）
    let short_sha = "a".repeat(63);
    assert!(
        matches!(
            parse_cli_manifest(&manifest_json(
                base_version,
                "linux-x86_64",
                "a",
                &short_sha,
                1
            )),
            Err(UpdateError::Manifest(_))
        ),
        "sha256 长度非 64 必须为 Manifest 错误"
    );

    // ③ sha256 含非 hex 字符（长度仍是 64）
    let non_hex_sha = format!("g{}", "a".repeat(63));
    assert_eq!(non_hex_sha.len(), 64);
    assert!(
        matches!(
            parse_cli_manifest(&manifest_json(
                base_version,
                "linux-x86_64",
                "a",
                &non_hex_sha,
                1
            )),
            Err(UpdateError::Manifest(_))
        ),
        "sha256 含非 hex 字符必须为 Manifest 错误"
    );

    // ④ version 非 semver
    assert!(
        matches!(
            parse_cli_manifest(&manifest_json(
                "0.1",
                "linux-x86_64",
                "a",
                &good_sha,
                1
            )),
            Err(UpdateError::Manifest(_))
        ),
        "version 非三段 semver 必须为 Manifest 错误"
    );

    // ⑤ platforms 为空
    let empty_platforms = json!({
        "schema": "pony-cli-manifest",
        "version": base_version,
        "platforms": {}
    })
    .to_string();
    assert!(
        matches!(
            parse_cli_manifest(&empty_platforms),
            Err(UpdateError::Manifest(_))
        ),
        "空 platforms 必须为 Manifest 错误（否则后续必然退化为平台缺失）"
    );
}

// ── C7-1：资产选择与更新计划 ────────────────────────────────────────────

/// 命中返回条目本身（asset/sha256/size 一致）；未命中返回 None（不猜测近似平台）。
#[test]
fn select_platform_asset_hits_and_misses() {
    let sha = sha256_hex(b"bin");
    let raw = manifest_json("0.1.184", "linux-x86_64", "pony-tui-linux", &sha, 123);
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    let hit = select_platform_asset(&manifest, "linux-x86_64")
        .expect("已有平台必须命中");
    assert_eq!(hit.asset, "pony-tui-linux");
    assert_eq!(hit.sha256, sha);
    assert_eq!(hit.size, 123);

    assert!(
        select_platform_asset(&manifest, "macos-aarch64").is_none(),
        "清单里没有的平台必须返回 None（由调用方转 UnsupportedPlatform）"
    );
}

/// 有更新 ⇒ Ok 且 is_downgrade=false、is_same=false，计划字段与清单一致。
#[test]
fn plan_update_plans_upgrade() {
    let sha = sha256_hex(b"bin");
    let raw = manifest_json("0.1.184", "linux-x86_64", "pony-tui-linux", &sha, 456);
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    let plan = plan_update(&manifest, "linux-x86_64", "0.1.183", false)
        .expect("更高版本必须给出计划");

    assert_eq!(plan.version, "0.1.184");
    assert_eq!(plan.asset, "pony-tui-linux");
    assert_eq!(plan.sha256, sha);
    assert_eq!(plan.size, 456);
    assert!(!plan.is_downgrade, "升级计划不得标记为降级");
    assert!(!plan.is_same, "版本不同时不得标记为「已最新」");
}

/// 版本相同且非 force ⇒ **`Ok` 且 `is_same == true`**（契约 C1：不走错误面，调用方映射为
/// 「当前已是最新版本」成功态、退出码 0）；force 时允许重装。
#[test]
fn plan_update_marks_same_version_and_allows_reinstall_only_with_force() {
    let sha = sha256_hex(b"bin");
    let raw = manifest_json("0.1.183", "linux-x86_64", "pony-tui-linux", &sha, 789);
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    let same = plan_update(&manifest, "linux-x86_64", "0.1.183", false)
        .expect("同版本非 force 不得走错误面（契约 C1：返回 is_same 计划）");
    assert!(same.is_same, "同版本必须标记 is_same=true");
    assert!(!same.is_downgrade, "同版本不得标记为降级");
    assert_eq!(same.version, "0.1.183");

    let forced = plan_update(&manifest, "linux-x86_64", "0.1.183", true)
        .expect("force 必须允许同版本重装");
    assert_eq!(forced.version, "0.1.183");
    assert!(!forced.is_downgrade, "同版本重装不得标记为降级");
}

/// 降级：非 force ⇒ `Err(Downgrade)`（错误串含「降级」或版本号）；force ⇒ Ok 且 is_downgrade=true。
#[test]
fn plan_update_rejects_downgrade_without_force_but_allows_with_force() {
    let sha = sha256_hex(b"bin");
    let raw = manifest_json("0.1.150", "linux-x86_64", "pony-tui-linux", &sha, 11);
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    // 非 force：必须拒绝，且错误串对用户有信息量。
    let error = plan_update(&manifest, "linux-x86_64", "0.1.183", false)
        .expect_err("降级且非 force 必须拒绝");
    let message = match error {
        UpdateError::Downgrade(message) => message,
        other => panic!("降级必须映射为 UpdateError::Downgrade，实际={other:?}"),
    };
    assert!(
        message.contains("降级") || message.contains("0.1.150") || message.contains("0.1.183"),
        "降级错误串必须说明是降级并给出版本号，实际={message}"
    );

    // force：允许，且必须显式标记 is_downgrade。
    let plan = plan_update(&manifest, "linux-x86_64", "0.1.183", true)
        .expect("force 必须允许降级");
    assert!(plan.is_downgrade, "force 降级必须标记 is_downgrade=true");
    assert!(!plan.is_same, "降级不得标记为「已最新」");
    assert_eq!(plan.version, "0.1.150");
}

/// 平台缺失 ⇒ `Err(UnsupportedPlatform)`，且**错误串必须列出清单已有平台**（可执行的出路）。
#[test]
fn plan_update_unsupported_platform_lists_known_platforms() {
    // Arrange：清单只有 macos-aarch64 + windows-x86_64 两个平台。
    let sha = sha256_hex(b"bin");
    let raw = json!({
        "schema": "pony-cli-manifest",
        "version": "0.1.184",
        "platforms": {
            "macos-aarch64": { "asset": "pony-macos", "sha256": sha, "size": 1 },
            "windows-x86_64": { "asset": "pony-win.exe", "sha256": sha, "size": 2 }
        }
    })
    .to_string();
    let manifest = parse_cli_manifest(&raw).expect("合法清单必须解析成功");

    // Act
    let error = plan_update(&manifest, "linux-x86_64", "0.1.183", false)
        .expect_err("清单没有当前平台必须报 UnsupportedPlatform");

    // Assert
    let message = match error {
        UpdateError::UnsupportedPlatform(message) => message,
        other => panic!("平台缺失必须映射为 UpdateError::UnsupportedPlatform，实际={other:?}"),
    };
    assert!(
        message.contains("macos-aarch64"),
        "错误串必须列出清单已有平台（macos-aarch64），实际={message}"
    );
    assert!(
        message.contains("windows-x86_64"),
        "错误串必须列出清单已有平台（windows-x86_64），实际={message}"
    );
}

// ── C7-1：流式 sha256 校验 ─────────────────────────────────────────────

/// sha256 正确 ⇒ Ok；改 1 字节 ⇒ Err(Signature)；文件不存在 ⇒ Err(Io)。
#[test]
fn verify_sha256_accepts_match_and_rejects_tampered_or_missing_file() {
    // Arrange：1 KiB 内容 + 正确摘要。
    let dir = TempDir::new("verify");
    let path = dir.join("artifact.bin");
    let content: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &content).expect("必须能写入测试制品");
    let expected = sha256_hex(&content);

    // ① 正确摘要 ⇒ Ok
    verify_sha256(&path, &expected).expect("摘要一致必须通过校验");

    // ② 改 1 字节 ⇒ Signature
    let mut tampered = content.clone();
    tampered[0] ^= 0xff;
    std::fs::write(&path, &tampered).expect("必须能改写测试制品");
    let error = verify_sha256(&path, &expected).expect_err("内容被改动后必须校验失败");
    assert!(
        matches!(error, UpdateError::Signature(_)),
        "摘要不符必须映射为 Signature，实际={error:?}"
    );

    // ③ 文件不存在 ⇒ Io
    let missing = dir.join("no-such-artifact.bin");
    let error = verify_sha256(&missing, &expected).expect_err("缺失文件必须报错");
    assert!(
        matches!(error, UpdateError::Io(_)),
        "文件不存在必须映射为 Io，实际={error:?}"
    );
}

/// 同号不同内容判定（`installed_matches_artifact`）：**只读**、绝不删文件，且
/// 「无法证明一致」（缺失/不可读）必须判为不一致 —— 自更新里它决定能不能说「已是最新」。
#[test]
fn installed_matches_artifact_is_read_only_and_fails_closed() {
    // Arrange：本机二进制（模拟本地构建/补丁版）与官方声明摘要。
    let dir = TempDir::new("installed-match");
    let path = dir.join("pony");
    let payload = b"LOCAL-PATCHED-BINARY";
    std::fs::write(&path, payload).expect("必须能写入本机二进制");
    let official = sha256_hex(payload);

    // ① 内容与声明逐字相同 ⇒ true，且文件原样保留。
    assert!(
        installed_matches_artifact(&path, &official),
        "内容与声明逐字节相同时必须判为一致"
    );
    assert_eq!(
        std::fs::read(&path).expect("目标必须仍可读"),
        payload.to_vec(),
        "判定必须只读，不得改动本机二进制"
    );

    // ② 同号但内容不同 ⇒ false，且**不得**删文件。这是与 `verify_sha256` 的关键差异：
    //    后者为丢弃坏下载件而删文件，前者面对的是用户正在运行的二进制，删掉就是灾难。
    let other = sha256_hex(b"OFFICIAL-RELEASE-BINARY");
    assert!(
        !installed_matches_artifact(&path, &other),
        "内容与声明不同时必须判为不一致（不得谎报已是最新）"
    );
    assert!(
        path.exists(),
        "判定过程绝不允许删除本机二进制（删除口径只属于 verify_sha256 的下载件）"
    );

    // ③ 摘要大小写不敏感（与 parse_cli_manifest 的规范化口径一致）。
    assert!(
        installed_matches_artifact(&path, &official.to_uppercase()),
        "大写摘要必须规范化后比较"
    );

    // ④ 文件缺失 ⇒ 不一致（fail-closed：无法证明一致就不能说「已是最新」）。
    assert!(
        !installed_matches_artifact(&dir.join("missing-pony"), &official),
        "文件缺失必须判为不一致"
    );
}

/// 不可逆面保护（C6-1/C6-5）：摘要不符时**绝不触碰**既有二进制，且不残留任何
/// `.new*` / `.part` 临时文件。
#[test]
fn sha_mismatch_leaves_existing_binary_untouched_without_residue() {
    // Arrange：既有二进制 + 一份摘要不符的下载产物。
    let dir = TempDir::new("sha-mismatch");
    let target = dir.join("pony");
    std::fs::write(&target, b"OLD-INSTALLED-BINARY").expect("必须能写入哨兵二进制");
    let downloaded = dir.join("pony.part-download");
    std::fs::write(&downloaded, b"NEW-BINARY").expect("必须能写入下载产物");
    let expected_for_other_payload = sha256_hex(b"something-else");

    // Act：校验失败（调用方在 install 之前必须停下）。
    let error = verify_sha256(&downloaded, &expected_for_other_payload)
        .expect_err("摘要不符必须阻止安装");

    // Assert
    assert!(matches!(error, UpdateError::Signature(_)));
    assert_eq!(
        std::fs::read(&target).expect("目标必须仍可读"),
        b"OLD-INSTALLED-BINARY".to_vec(),
        "校验失败不得触碰既有二进制（逐字节不变）"
    );
    let residues: Vec<String> = std::fs::read_dir(&dir.path)
        .expect("必须能列目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".new") || name.contains(".part") || name.ends_with(".update.lock"))
        .collect();
    assert!(
        residues.is_empty(),
        "校验失败路径不得残留临时/锁文件，实际残留={residues:?}"
    );
}

// ── C1：平台标识映射 ────────────────────────────────────────────────────

/// 平台标识必须与发布侧一致（5 项白名单）；未知 OS/ARCH 一律 `None`（不猜测近似平台）。
#[test]
fn current_platform_matches_os_arch_whitelist() {
    let expected = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        ("windows", "x86_64") => Some("windows-x86_64"),
        _ => None,
    };
    assert_eq!(
        current_platform(),
        expected,
        "平台标识必须与本机 os/arch 的发布侧白名单严格一致（未知组合返回 None）"
    );
}

// ── C1/C7-1：原子安装（unix） ───────────────────────────────────────────

/// 正常安装：目标**逐字节等于**下载产物、具备可执行位、收据字段正确、无 `.new-*` 残留。
#[cfg(unix)]
#[test]
fn install_atomically_replaces_target_with_identical_executable_bytes() {
    use std::os::unix::fs::PermissionsExt;

    // Arrange
    let dir = TempDir::new("install-ok");
    let downloaded = dir.join("downloaded.bin");
    let payload = b"#!/bin/sh\nexit 0\n".to_vec();
    std::fs::write(&downloaded, &payload).expect("必须能写入下载产物");
    let target = dir.join("pony");
    std::fs::write(&target, b"OLD-BINARY").expect("必须能写入旧二进制");

    // Act
    let receipt = install_atomically(&downloaded, &target).expect("安装必须成功");

    // Assert
    assert_eq!(receipt.target, target, "收据必须回报真实安装目标");
    assert_eq!(
        receipt.bytes,
        payload.len() as u64,
        "收据字节数必须等于制品长度"
    );
    assert_eq!(
        std::fs::read(&target).expect("目标必须可读"),
        payload,
        "安装后目标必须逐字节等于下载产物"
    );
    let mode = std::fs::metadata(&target)
        .expect("目标元数据必须可读")
        .permissions()
        .mode();
    assert_ne!(
        mode & 0o111,
        0,
        "安装后必须带可执行位，实际 mode={mode:o}"
    );
    let residues: Vec<String> = std::fs::read_dir(&dir.path)
        .expect("必须能列目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".new") || name.contains(".part"))
        .collect();
    assert!(
        residues.is_empty(),
        "成功路径不得残留临时文件，实际残留={residues:?}"
    );
}

/// 目标目录只读 ⇒ `NotWritable`，且目录内**不产生**任何新文件。
#[cfg(unix)]
#[test]
fn install_atomically_reports_not_writable_for_read_only_directory() {
    use std::os::unix::fs::PermissionsExt;

    // Arrange：制品放在可写目录，目标落在只读目录。
    let dir = TempDir::new("install-readonly");
    let downloaded = dir.join("downloaded.bin");
    std::fs::write(&downloaded, b"NEW-BINARY").expect("必须能写入下载产物");
    let readonly_dir = dir.join("readonly");
    std::fs::create_dir_all(&readonly_dir).expect("必须能创建只读目录");
    let target = readonly_dir.join("pony");
    std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o555))
        .expect("必须能把目录设为只读");

    // 收尾保证：无论断言是否失败，Drop 前都必须恢复 0o755（否则污染 temp 清理）。
    struct RestorePerms(PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(
                &self.0,
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }
    let _restore = RestorePerms(readonly_dir.clone());

    // Act
    let error = install_atomically(&downloaded, &target)
        .expect_err("只读目标目录必须安装失败");

    // Assert
    assert!(
        matches!(error, UpdateError::NotWritable(_)),
        "只读目录必须映射为 NotWritable，实际={error:?}"
    );
    let entries: Vec<String> = std::fs::read_dir(&readonly_dir)
        .expect("必须能列只读目录")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        entries.is_empty(),
        "只读目录内不得产生任何新文件（含临时文件），实际={entries:?}"
    );
}

// ── 控制面预算与错误链（ADR 0095 的机械收口） ───────────────────────────

#[test]
fn control_plane_budget_is_read_idle_based_not_five_second_total() {
    // 只锁「不许退回 5s 总预算」这一条：代理链路上 175KB 的 releases 列表实测 1.7~3.4s，
    // 5s 总预算会把「慢」误判成「错」（现场工单即此形态）。
    assert_eq!(CONTROL_PLANE_CONNECT_TIMEOUT, Duration::from_secs(5));
    assert_eq!(CONTROL_PLANE_READ_TIMEOUT, Duration::from_secs(10));
    assert!(
        CONTROL_PLANE_TOTAL_TIMEOUT >= Duration::from_secs(30),
        "控制面总预算不得低于 30s，实际={CONTROL_PLANE_TOTAL_TIMEOUT:?}"
    );
    assert!(
        CONTROL_PLANE_TOTAL_TIMEOUT > CONTROL_PLANE_READ_TIMEOUT,
        "总预算必须严格大于空闲读超时，否则读超时永远不生效"
    );
}

#[test]
fn error_chain_flattens_nested_sources_into_one_line() {
    #[derive(Debug)]
    struct Cause;
    impl std::fmt::Display for Cause {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("operation timed out")
        }
    }
    impl std::error::Error for Cause {}

    #[derive(Debug)]
    struct Outer(Cause);
    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("error decoding response body")
        }
    }
    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    assert_eq!(
        describe_error_chain(&Outer(Cause)),
        "error decoding response body：operation timed out",
        "外层摘要必须带上 source 链，否则用户拿不到可诊断结论"
    );
}

// ── MinIO 首选 + GitHub 兜底（白名单 / 资产基址拼装 / 发布检查解析） ──

#[test]
fn production_allowlist_includes_minio_mirror_and_rejects_plaintext_or_foreign() {
    let config = UpdateConfig {
        mirror_base: Some(DEFAULT_UPDATE_MIRROR_BASE.to_string()),
        api_base: DEFAULT_UPDATE_API_BASE.to_string(),
        repo: DEFAULT_UPDATE_REPO.to_string(),
        manifest_url: None,
        download_budget: Duration::from_secs(DEFAULT_DOWNLOAD_BUDGET_SECS),
        allow_insecure: false,
        user_agent: "pony-update/test".to_string(),
    };
    let minio_https = reqwest::Url::parse("https://s3.ponyjob.top/pony-agent/pony-cli-latest.json")
        .expect("valid url");
    assert!(url_allowed(&minio_https, &config), "MinIO HTTPS 镜像必须在受信白名单内");

    let minio_http = reqwest::Url::parse("http://s3.ponyjob.top/pony-agent/pony-cli-latest.json")
        .expect("valid url");
    assert!(!url_allowed(&minio_http, &config), "生产模式不得放行明文 HTTP");

    let foreign = reqwest::Url::parse("https://evil.example/pony-cli-latest.json")
        .expect("valid url");
    assert!(!url_allowed(&foreign, &config), "未知域名必须拒绝");
}

#[test]
fn asset_download_url_preserves_mirror_bucket_prefix() {
    let sha = sha256_hex(b"payload");
    let manifest = parse_cli_manifest(&manifest_json(
        "0.1.219",
        "linux-x86_64",
        "pony-tui_0.1.219_linux-x86_64",
        &sha,
        7,
    ))
    .expect("manifest");
    let config = UpdateConfig {
        mirror_base: Some(DEFAULT_UPDATE_MIRROR_BASE.to_string()),
        api_base: DEFAULT_UPDATE_API_BASE.to_string(),
        repo: DEFAULT_UPDATE_REPO.to_string(),
        manifest_url: None,
        download_budget: Duration::from_secs(DEFAULT_DOWNLOAD_BUDGET_SECS),
        allow_insecure: false,
        user_agent: "pony-update/test".to_string(),
    };
    let resolved = ResolvedRelease {
        manifest,
        manifest_url: "https://s3.ponyjob.top/pony-agent/manifests/pony-cli-0.1.219.json"
            .to_string(),
        assets: BTreeMap::new(),
        asset_base_url: Some("https://s3.ponyjob.top/pony-agent".to_string()),
        release_notes: None,
    };
    let url = asset_download_url(&resolved, &config, "pony-tui_0.1.219_linux-x86_64")
        .expect("asset url");
    assert_eq!(
        url,
        "https://s3.ponyjob.top/pony-agent/pony-tui_0.1.219_linux-x86_64",
        "即使清单来自 manifests/ 子路径，制品仍须拼接到镜像桶根目录下"
    );
}

#[test]
fn parse_release_check_payload_supports_minio_latest_and_github_release() {
    let minio = json!({
        "version": "0.1.218",
        "notes": "release notes",
        "pub_date": "2026-12-29T11:07:12Z",
        "platforms": {}
    });
    assert_eq!(
        parse_release_check_payload(&minio),
        Some(("0.1.218".to_string(), Some("release notes".to_string()), None))
    );

    let github = json!({
        "tag_name": "v0.1.219",
        "body": "github body",
        "html_url": "https://github.com/lanhui100/pony-agent/releases/tag/v0.1.219"
    });
    assert_eq!(
        parse_release_check_payload(&github),
        Some((
            "0.1.219".to_string(),
            Some("github body".to_string()),
            Some("https://github.com/lanhui100/pony-agent/releases/tag/v0.1.219".to_string()),
        ))
    );

    assert_eq!(parse_release_check_payload(&json!({ "version": "bad" })), None);
}

#[test]
fn desktop_manifest_status_retries_only_server_errors() {
    let not_found = classify_manifest_status(reqwest::StatusCode::NOT_FOUND);
    assert_eq!(not_found.code, "unpublished");
    assert!(!not_found.retryable);

    let rate_limited = classify_manifest_status(reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rate_limited.code, "rate-limited");
    assert!(!rate_limited.retryable);

    let client_err = classify_manifest_status(reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(client_err.code, "http-error");
    assert!(!client_err.retryable);

    let server_err = classify_manifest_status(reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(server_err.code, "http-error");
    assert!(server_err.retryable);
}

#[test]
fn sanitize_url_strips_credentials_query_and_fragment() {
    assert_eq!(
        sanitize_url_for_log(
            "https://alice:secret@s3.ponyjob.top:8443/pony-agent/pony-cli-latest.json?sig=abc&token=xyz#top"
        ),
        "https://s3.ponyjob.top:8443/pony-agent/pony-cli-latest.json"
    );
    assert_eq!(
        sanitize_url_for_log(
            "https://objects.githubusercontent.com/release-asset/123?X-Amz-Signature=deadbeef"
        ),
        "https://objects.githubusercontent.com/release-asset/123"
    );
}

#[test]
fn sanitize_error_text_redacts_proxy_credentials_and_signed_queries() {
    let raw = "请求 https://objects.githubusercontent.com/a/b?sig=secret123 失败：proxy http://user:pass@127.0.0.1:7890 rejected";
    let sanitized = sanitize_error_text(raw);
    assert!(!sanitized.contains("secret123"), "query 签名必须被剥离：{sanitized}");
    assert!(!sanitized.contains("user:pass"), "代理凭据必须被脱敏：{sanitized}");
    assert!(sanitized.contains("https://objects.githubusercontent.com/a/b"));
    assert!(sanitized.contains("http://***@127.0.0.1:7890"));
}

#[test]
fn sanitize_error_text_handles_ipv6_literals_and_bracketed_urls() {
    let ipv6_raw = "connect http://[::1]:8080/api?token=secret999#frag-x and http://alice:pwd@[2001:db8::1]:8443/p?X-Amz-Signature=topsecret";
    let ipv6_clean = sanitize_error_text(ipv6_raw);
    assert!(!ipv6_clean.contains("secret999"), "IPv6 query 必须脱敏：{ipv6_clean}");
    assert!(!ipv6_clean.contains("frag-x"), "IPv6 fragment 必须脱敏：{ipv6_clean}");
    assert!(!ipv6_clean.contains("alice:pwd"), "IPv6 userinfo 必须脱敏：{ipv6_clean}");
    assert!(!ipv6_clean.contains("topsecret"), "IPv6 签名参数必须脱敏：{ipv6_clean}");
    assert!(ipv6_clean.contains("http://[::1]:8080/api"), "{ipv6_clean}");
    assert!(ipv6_clean.contains("http://***@[2001:db8::1]:8443/p"), "{ipv6_clean}");

    let wrapped = "failed [https://example.com/a?sig=leak123]";
    assert_eq!(sanitize_error_text(wrapped), "failed [https://example.com/a]");

    // 回归：中文/全角标点紧邻 URL 时不得在非 UTF-8 字符边界切片 panic
    assert_eq!(
        sanitize_error_text("更新地址非法：https://h/p?sig=leak"),
        "更新地址非法：https://h/p"
    );
    assert_eq!(
        sanitize_error_text("（https://h/x?token=t）"),
        "（https://h/x）"
    );
    assert_eq!(
        sanitize_error_text("代理错误：http://alice:secret@proxy.local:7890/path?sig=1（重试）"),
        "代理错误：http://***@proxy.local:7890/path（重试）"
    );
}

#[test]
fn phase_log_buffer_collects_silently_when_not_verbose() {
    let mut buf = PhaseLogBuffer::new(PhaseLogMode::Buffered);
    buf.record("discover", "ok", "manifest=https://s3.ponyjob.top/pony-agent/pony-cli-latest.json");
    assert_eq!(buf.entries().len(), 1);
    assert!(buf.entries()[0].contains("phase=discover status=ok"));

    let mut verbose_buf = PhaseLogBuffer::new(PhaseLogMode::Verbose);
    verbose_buf.record("discover", "ok", "manifest=https://s3.ponyjob.top/pony-agent/pony-cli-latest.json");
    assert!(verbose_buf.entries().is_empty(), "verbose 模式直接实时输出，不重复缓冲");
}

#[test]
fn strip_ansi_and_control_removes_escape_sequences() {
    let dirty = "\x1b[31mfeat: red\x1b[0m\r\n\x1b]0;evil-title\x07fix: clean\x00\x07";
    assert_eq!(strip_ansi_and_control(dirty), "feat: red\nfix: clean");
    // 回归：ESC 后紧跟多字节 UTF-8（中文/emoji）不得在非字符边界切片 panic，且保留正文
    assert_eq!(strip_ansi_and_control("\x1b中abc"), "中abc");
    assert_eq!(strip_ansi_and_control("\x1b✨ok"), "✨ok");
    // 标准 2 字节 / nF ESC 序列正常剥离
    assert_eq!(strip_ansi_and_control("\x1bcReset\x1b(BText"), "ResetText");
    // 连续 ESC 后跟合法 CSI 仍能完整剥离
    assert_eq!(strip_ansi_and_control("\x1b\x1b[32mok\x1b[0m"), "ok");
}

#[test]
fn format_release_notes_summary_prioritizes_features_and_fixes_and_caps_items() {
    let raw = "\
# pony-agent release notes (v0.1.219 → v0.1.220)
## ✨ Features/新功能
- feat(tui): 新增状态栏 \\#403 ([06faa0cf])
- feat(cli): 新增更新摘要 \\#405 ([12345678])
## 🐛 Bug Fixes/修复
- fix(core): 修复脱敏 \\#406 ([abcdef01])
## 🧹 Maintenance/维护
- chore(ci): 内部维护 \\#407 ([11111111])
";
    let summary = format_release_notes_summary(raw, "0.1.192", "0.1.193", "lanhui100/pony-agent", 2)
        .expect("应生成摘要");
    assert!(summary.contains("更新内容（v0.1.193）："), "{summary}");
    assert!(summary.contains("[新功能]"), "{summary}");
    assert!(summary.contains("feat(tui): 新增状态栏 #403"), "{summary}");
    assert!(!summary.contains("[06faa0cf]"), "末尾短 SHA 应清理：{summary}");
    assert!(summary.contains("其余 2 项变更见 https://github.com/lanhui100/pony-agent/releases"), "{summary}");

    let multi = format_release_notes_summary(raw, "0.1.190", "0.1.193", "lanhui100/pony-agent", 8)
        .expect("跨多版本也应生成摘要");
    assert!(multi.contains("更新内容（最新一版 v0.1.193 主要变更）："), "{multi}");
}

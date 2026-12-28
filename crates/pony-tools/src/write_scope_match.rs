//! 写域白名单匹配（**单源**）。
//!
//! ## 为什么独立成模块
//!
//! 写域在项目里有两处消费方，历史上各自实现了一份同构但不同源的匹配逻辑：
//!
//! 1. **工具级实时拦截**（`pony-tools/src/tools/paths.rs` 的 `enforce_allowed_write_scopes`）
//!    —— 子智能体调用写工具时按目标路径逐次判定；
//! 2. **回合后置校验**（`pony-agent-core/src/agent/subagent_runtime.rs` 的
//!    `rel_path_matches_write_scopes`）—— 对比回合前后 git 快照差集，找出越界路径。
//!
//! 两份实现都只做 `rel.starts_with(scope_path)` 的**字面前缀**匹配，因此模型按
//! 惯例写的 `.dev-team/audit-agent-team/**` 里的 `**` 被当作一个字面路径段，
//! **永远匹配不上真实文件**——子智能体连自己写域内的文件都会被判越界。
//! 语义漂移此前无人看守，故在此收口为单源。
//!
//! ## 语义（改动前先读）
//!
//! 1. **通配仅支持结尾 `/**`**，表示「该目录及其下任意深度」。不支持 `*`、中间通配、
//!    `?`、字符类——出现即视为**非法写域**（[`normalize_write_scope`] 报错），
//!    而不是静默降级成字面量（静默降级正是本次要修的缺陷形态）。
//! 2. **目录前缀语义不变**：不含通配的 `src/agent` 仍表示「该目录及其下」，
//!    与既有 `starts_with` 行为逐字兼容——这是向后兼容的硬约束。
//! 3. **拒绝面不变**：绝对路径、`..`、盘符前缀、`.`、空串一律非法；
//!    `.tmp/worktrees` 恒为拒绝区（隔离 worktree 目录不可跨界写入）。
//! 4. `allowed_scopes` 为空 ⇒ **不匹配任何路径**（调用方按「严格只读」解释）。
//!
//! ## 与 dsh 的对照
//!
//! dsh 把 `writeScopes` 明确定义为 **advisory 前缀 + 重叠告警**，不假装是锁。
//! 本模块仍按 pony 现有契约提供硬边界，但**只**在工具级实时拦截（路径确定、
//! 归因确定）处强制；回合后置 git 差集检查因归因不确定（共享工作区里宿主与
//! 并发队友的改动会混进同一个 diff），其判定策略见
//! `subagent_runtime::detect_git_write_scope_violations_excluding_peers`。

use std::path::{Component, Path};

/// 结尾通配后缀：仅此一种通配形态受支持。
const RECURSIVE_SUFFIX: &str = "/**";

/// 归一化并校验单个写域条目。
///
/// 返回 `Ok(Some(prefix))`：合法写域，`prefix` 为去掉结尾 `/**` 与尾 `/` 后的
/// 工作区相对目录；`Ok(None)`：该条目无法解析为工作区相对路径（调用方按「不匹配」
/// 处理，工具级则按「非法写域」拒绝）。
///
/// # Errors
///
/// 条目含不支持的通配形态（`*`、`?`、`[`、中间 `**`）时返回 `Err`，要求调用方
/// 显式拒绝该写域，而不是把它当字面量放行或静默跳过。
pub fn normalize_write_scope(raw_scope: &str) -> Result<Option<String>, String> {
    let trimmed = raw_scope.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('/') || trimmed.contains("..") || trimmed.contains(':') {
        return Ok(None);
    }

    // 剥掉结尾 `/**`（唯一受支持的通配）。
    let (body, _recursive) = match trimmed.strip_suffix(RECURSIVE_SUFFIX) {
        Some(prefix) => (prefix, true),
        None => (trimmed.as_str(), false),
    };

    // 其余位置出现任何通配字符都是未定义语义：拒绝，而不是猜。
    if body.contains('*') || body.contains('?') || body.contains('[') || body.contains(']') {
        return Err(format!(
            "write scope `{raw_scope}` uses an unsupported wildcard; only a trailing `/**` is allowed"
        ));
    }

    // 与既有 `normalize_write_scopes` / `subagent_boundary_controls_test` 口径完全对齐：
    // `.` 与 `./` 前缀视为非法工作区相对路径，拒绝而不是静默剥离。
    if body == "." || body.starts_with("./") {
        return Ok(None);
    }
    let clean = body.trim_end_matches('/');
    if clean.is_empty() || clean == "." {
        return Ok(None);
    }
    let valid = Path::new(clean)
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if !valid {
        return Ok(None);
    }
    Ok(Some(clean.to_string()))
}

/// 校验一组写域是否全部合法（供工具面在**执行前**拒绝非法配置）。
///
/// 语义：任一条目含不支持通配即整体拒绝——写域是安全边界，
/// 「一半生效」比「全不生效」更危险。
pub fn validate_write_scopes(scopes: &[String]) -> Result<(), String> {
    for scope in scopes {
        normalize_write_scope(scope)?;
    }
    Ok(())
}

/// 判定工作区相对路径 `rel_path` 是否落在任一写域内。
///
/// `allowed_scopes` 为空 ⇒ 恒 `false`（严格只读由调用方解释为拒绝）。
/// 非法条目（绝对路径 / `..` / 未知通配）一律不匹配。
pub fn rel_path_matches_write_scopes(rel_path: &str, allowed_scopes: &[String]) -> bool {
    if allowed_scopes.is_empty() {
        return false;
    }
    let rel = Path::new(rel_path);
    // 越界路径恒不匹配（防 `../` 逃逸与绝对路径）。
    if rel
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
    {
        return false;
    }
    // 隔离 worktree 目录是拒绝区；受控 `.tmp` 是允许区（与既有实现逐字一致）。
    if rel.starts_with(Path::new(".tmp/worktrees")) {
        return false;
    }
    if rel.starts_with(Path::new(".tmp")) {
        return true;
    }
    for raw_scope in allowed_scopes {
        let Ok(Some(prefix)) = normalize_write_scope(raw_scope) else {
            continue;
        };
        if rel.starts_with(Path::new(&prefix)) {
            return true;
        }
    }
    false
}

/// 判定两组写域是否存在**重叠**（任一方覆盖另一方的任一路径）。
///
/// 用于任务级写域的 **advisory 重叠告警**（决策见 ADR
/// `2026-12-09-task-write-scope-advisory`）：任务级写域是协调元数据，不是硬边界，
/// 重叠只提示、不拦写。放在本模块是为了与硬边界判定**同源**——重叠与否必须按
/// [`rel_path_matches_write_scopes`] 的同一套匹配语义计算，否则告警会与真实拦截面不一致。
///
/// 判定方式：把每组写域的归一化前缀两两比对，任一方是另一方的前缀即视为重叠
/// （`src` 与 `src/agent` 重叠；`src` 与 `docs` 不重叠）。非法条目被跳过（不告警），
/// 与「非法写域不匹配」的口径一致。
pub fn write_scopes_overlap(a: &[String], b: &[String]) -> bool {
    let normalize_all = |scopes: &[String]| -> Vec<String> {
        scopes
            .iter()
            .filter_map(|raw| normalize_write_scope(raw).ok().flatten())
            .collect()
    };
    let left = normalize_all(a);
    let right = normalize_all(b);
    left.iter().any(|l| {
        right.iter().any(|r| {
            Path::new(l).starts_with(Path::new(r)) || Path::new(r).starts_with(Path::new(l))
        })
    })
}


/// 计算两组写域的单调交集（只收紧、绝不放宽）。
///
/// - `(None, x) | (x, None)` ⇒ 保留已约束侧（经校验归一化）
/// - 任一侧为 `Some([])` ⇒ `Ok(Some([]))`（严格只读）
/// - 两侧均非空 ⇒ 两两前缀包含取较窄者（如 `src/**` ∩ `src/ui/**` → `["src/ui"]`）；
///   完全不相交（如 `docs/**` ∩ `src/**`）收敛为 `Ok(Some([]))`（严格只读，绝不放宽为 `None`）。
pub fn intersect_write_scopes(
    parent: Option<&[String]>,
    child: Option<&[String]>,
) -> Result<Option<Vec<String>>, String> {
    let normalize_list = |scopes: &[String]| -> Result<Vec<String>, String> {
        validate_write_scopes(scopes)?;
        let mut out = Vec::new();
        for raw in scopes {
            let norm = normalize_write_scope(raw)?.ok_or_else(|| {
                format!("write scope `{raw}` is not a valid workspace-relative directory")
            })?;
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
        Ok(out)
    };
    match (parent, child) {
        (None, None) => Ok(None),
        (Some(a), None) => Ok(Some(normalize_list(a)?)),
        (None, Some(b)) => Ok(Some(normalize_list(b)?)),
        (Some(a), Some(b)) => {
            let left = normalize_list(a)?;
            let right = normalize_list(b)?;
            if left.is_empty() || right.is_empty() {
                return Ok(Some(Vec::new()));
            }
            let mut out = Vec::new();
            for l in &left {
                for r in &right {
                    let narrower = if Path::new(l).starts_with(Path::new(r)) {
                        Some(l)
                    } else if Path::new(r).starts_with(Path::new(l)) {
                        Some(r)
                    } else {
                        None
                    };
                    if let Some(n) = narrower {
                        if !out.contains(n) {
                            out.push(n.clone());
                        }
                    }
                }
            }
            Ok(Some(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn disjoint_scopes_do_not_overlap() {
        assert!(!write_scopes_overlap(&scopes(&["src"]), &scopes(&["docs"])));
        assert!(!write_scopes_overlap(
            &scopes(&[".dev-team/a/**"]),
            &scopes(&[".dev-team/b/**"])
        ));
        // 同名前缀的不同目录不是重叠（`src` vs `srcs`）。
        assert!(!write_scopes_overlap(&scopes(&["src"]), &scopes(&["srcs"])));
        // 任一方为空 ⇒ 无重叠可谈。
        assert!(!write_scopes_overlap(&[], &scopes(&["src"])));
        assert!(!write_scopes_overlap(&scopes(&["src"]), &[]));
    }

    #[test]
    fn nested_and_identical_scopes_overlap() {
        // 完全相同。
        assert!(write_scopes_overlap(&scopes(&["src"]), &scopes(&["src"])));
        // 父子嵌套，两个方向都要判到。
        assert!(write_scopes_overlap(&scopes(&["src"]), &scopes(&["src/agent"])));
        assert!(write_scopes_overlap(&scopes(&["src/agent"]), &scopes(&["src"])));
        // 结尾 `/**` 与其裸目录是同一范围。
        assert!(write_scopes_overlap(
            &scopes(&[".dev-team/a/**"]),
            &scopes(&[".dev-team/a"])
        ));
        // 多条目中只要有一对重叠即为重叠。
        assert!(write_scopes_overlap(
            &scopes(&["docs", "src/agent"]),
            &scopes(&["tests", "src"])
        ));
    }

    #[test]
    fn overlap_ignores_invalid_scopes() {
        // 非法条目不参与判定，也不会让本不重叠的两组变成重叠。
        assert!(!write_scopes_overlap(
            &scopes(&["src", "../escape"]),
            &scopes(&["docs"])
        ));
        // 全非法 ⇒ 无重叠。
        assert!(!write_scopes_overlap(
            &scopes(&["/abs", "src/*"]),
            &scopes(&["docs"])
        ));
    }

    #[test]
    fn trailing_recursive_wildcard_matches_nested_files() {
        let allowed = scopes(&[".dev-team/audit-agent-team/**"]);
        assert!(rel_path_matches_write_scopes(
            ".dev-team/audit-agent-team/REPORT.md",
            &allowed
        ));
        assert!(rel_path_matches_write_scopes(
            ".dev-team/audit-agent-team/nested/deep/a.md",
            &allowed
        ));
    }

    #[test]
    fn trailing_recursive_wildcard_does_not_leak_to_sibling_dirs() {
        let allowed = scopes(&[".dev-team/audit-agent-team/**"]);
        assert!(!rel_path_matches_write_scopes(
            ".dev-team/other/x.md",
            &allowed
        ));
        assert!(!rel_path_matches_write_scopes("package.json", &allowed));
    }

    #[test]
    fn plain_directory_prefix_stays_backward_compatible() {
        let allowed = scopes(&["src/agent"]);
        assert!(rel_path_matches_write_scopes("src/agent/mod.rs", &allowed));
        assert!(rel_path_matches_write_scopes("src/agent", &allowed));
        assert!(!rel_path_matches_write_scopes("src/agents/mod.rs", &allowed));
        assert!(!rel_path_matches_write_scopes("src/other.rs", &allowed));
    }

    #[test]
    fn unsupported_wildcards_are_rejected_not_treated_as_literals() {
        for bad in ["src/*/a", "src/*", "src/**/nested", "src/a?", "src/[ab]"] {
            assert!(
                normalize_write_scope(bad).is_err(),
                "`{bad}` should be rejected as unsupported wildcard"
            );
        }
        assert!(validate_write_scopes(&scopes(&["src/*"])).is_err());
        // 合法条目混非法条目 ⇒ 整体拒绝。
        assert!(validate_write_scopes(&scopes(&["src", "docs/*"])).is_err());
        assert!(validate_write_scopes(&scopes(&["src", "docs/**"])).is_ok());
    }

    #[test]
    fn invalid_scopes_never_match() {
        for bad in ["", "/abs/path", "../escape", "C:/win", ".", "./", "./src"] {
            let allowed = scopes(&[bad]);
            assert!(
                !rel_path_matches_write_scopes("anything/x.md", &allowed),
                "`{bad}` must not match"
            );
            assert!(
                matches!(normalize_write_scope(bad), Ok(None)),
                "`{bad}` must normalize to Ok(None)"
            );
        }
    }

    #[test]
    fn escaping_relative_paths_never_match() {
        let allowed = scopes(&["src"]);
        assert!(!rel_path_matches_write_scopes("../src/x.rs", &allowed));
        assert!(!rel_path_matches_write_scopes("/src/x.rs", &allowed));
    }

    #[test]
    fn empty_scopes_match_nothing() {
        assert!(!rel_path_matches_write_scopes("src/x.rs", &[]));
    }

    #[test]
    fn controlled_tmp_is_allowed_but_worktrees_denied() {
        let allowed = scopes(&["src"]);
        assert!(rel_path_matches_write_scopes(".tmp/scratch.txt", &allowed));
        assert!(!rel_path_matches_write_scopes(
            ".tmp/worktrees/wt-1/x.rs",
            &allowed
        ));
    }

    #[test]
    fn intersect_write_scopes_narrows_monotonically_and_disjoint_is_readonly() {
        assert_eq!(intersect_write_scopes(None, None).unwrap(), None);
        assert_eq!(
            intersect_write_scopes(None, Some(&scopes(&["src/**"]))).unwrap(),
            Some(scopes(&["src"]))
        );
        assert_eq!(
            intersect_write_scopes(Some(&scopes(&["src/**"])), Some(&scopes(&["src/ui/**"])))
                .unwrap(),
            Some(scopes(&["src/ui"]))
        );
        assert_eq!(
            intersect_write_scopes(Some(&scopes(&["docs/**"])), Some(&scopes(&["src/**"])))
                .unwrap(),
            Some(vec![])
        );
        assert_eq!(
            intersect_write_scopes(Some(&scopes(&[])), Some(&scopes(&["src/**"]))).unwrap(),
            Some(vec![])
        );
        assert!(intersect_write_scopes(Some(&scopes(&["../outside"])), None).is_err());
    }
}

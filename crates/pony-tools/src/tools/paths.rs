//! workspace 路径解析与判定：workspace 相对路径、root 解析、路径分类（读/写/授权）、
//! 受控 tmp 目录、别名额与路径修复。供文件工具面与 Run cwd 解析共用。
use super::{ToolRouter, ToolCall, ToolExecutionContext, Value, PathBuf, Path, ToolResult, error_result, Component, fs};

pub(super) const MAX_PATH_REPAIR_SEARCH_FILES: usize = 2_000;

impl ToolRouter {
    pub fn extract_call_workspace_id<'a>(
        &self,
        call: &'a ToolCall,
        context: &'a ToolExecutionContext,
    ) -> Option<&'a str> {
        call.arguments
            .get("workspaceId")
            .or_else(|| call.arguments.get("workspace_id"))
            .and_then(Value::as_str)
            .or(context.workspace_id.as_deref())
    }

    pub(super) fn resolve_workspace_path(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err(("invalid_path".to_string(), "文件路径不能为空。".to_string()));
        }

        let canonical = match self.canonicalize_workspace_target(trimmed, context, ws_id) {
            Ok(canonical) => canonical,
            Err(primary_error) if primary_error.0 == "skill_disallowed_by_policy" => {
                return Err(primary_error);
            }
            Err(primary_error) => match self.try_repair_file_path(trimmed, context, ws_id) {
                Ok(Some(repaired)) => {
                    let root = self.resolved_workspace_root(context, ws_id)?;
                    Self::enforce_skill_read_policy(&repaired, &repaired, &root, context)?;
                    repaired
                }
                Ok(None) => return Err(primary_error),
                Err(repair_error) => return Err(repair_error),
            },
        };
        if !canonical.is_file() {
            return Err((
                "invalid_path".to_string(),
                format!(
                    "目标不是文件：{}。",
                    self.display_resolved_workspace_relative(&canonical, context, ws_id)
                ),
            ));
        }

        Ok(canonical)
    }
}

impl ToolRouter {
    /// 会话级 root 解析（PA-080 consultant 方案 A / Phase 1 加固）：优先取调用上下文的会话 workspace root
    /// （`execute_with_workspace_root` / `execute_with_context` 注入，显式不可变）；
    /// 其次按 `workspace_id` 经注入的 resolver 解析；
    /// 若提供了未注册或不存在的 `workspace_id`，严格 Fail-closed 拒绝并返回错误，绝不静默回退默认 cwd；
    /// 仅在未提供上下文且未指定 `workspace_id` 时，回退构造时的默认 root。
    pub fn resolved_workspace_root(
        &self,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        if let Some(session_root) = &context.workspace_root {
            return Ok(session_root.clone());
        }
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        if let Some(ws_id) = ws_id.filter(|value| !value.trim().is_empty()) {
            if let Some(resolver) = &self.root_resolver {
                if let Some(root) = resolver(ws_id) {
                    return Ok(root);
                }
                return Err((
                    "invalid_workspace".to_string(),
                    format!("工作区 `{ws_id}` 未注册或不存在。"),
                ));
            }
            return Err((
                "invalid_workspace".to_string(),
                format!("工作区 `{ws_id}` 未注册。"),
            ));
        }
        Ok(self.workspace_root.clone())
    }
}

impl ToolRouter {
    /// 受控 tmp 目录（PA-080）：`<root>/.tmp/`，与 PA-078 导入目录布局一致。
    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    pub(super) fn controlled_tmp_dir(&self, root: &Path) -> PathBuf {
        root.join(".tmp")
    }
}

impl ToolRouter {
    /// 受控 tmp 判定目录列表（PA-080 consultant 修复 / Phase 1 多工作区物理隔离）：除 `<root>/.tmp/` 外，
    /// 覆盖 PA-078 附件导入的 fallback 布局 `<temp_dir>/pony-agent/<workspace_id>/.tmp/imports/`，
    /// 保证多工作区并发任务的 fallback 临时目录物理隔离。
    pub(super) fn controlled_tmp_dirs(&self, root: &Path, workspace_id: Option<&str>) -> Vec<PathBuf> {
        let ws_subdir = workspace_id.unwrap_or("default");
        vec![
            self.controlled_tmp_dir(root),
            std::env::temp_dir()
                .join(crate::attachment_import::FALLBACK_TEMP_SUBDIR)
                .join(ws_subdir)
                .join(crate::attachment_import::IMPORT_RELATIVE_DIR),
        ]
    }
}

impl ToolRouter {
    /// 判断当前工具执行上下文是否允许工作区外读取（`full_access` 模式或本会话已授权工作区外读取）。
    /// 2A：仅作用于读取路径，写入路径仍受工作区边界与 `read-write` 显式授权约束。
    fn allow_external_read(&self, context: &ToolExecutionContext) -> bool {
        let execution_policy = context
            .dispatch_context
            .as_ref()
            .and_then(|d| d.execution_policy.as_ref());
        let effective_mode = context.tool_authorization_mode.as_deref().or_else(|| {
            context
                .dispatch_context
                .as_ref()
                .and_then(|d| d.tool_authorization_mode.as_deref())
        });
        if crate::path_permission::effective_external_read_allowed(
            execution_policy,
            effective_mode,
        ) {
            return true;
        }
        let effective_session = context.session_id.as_deref().or_else(|| {
            context
                .dispatch_context
                .as_ref()
                .and_then(|d| d.session_id.as_deref())
        });
        self.authorize_store
            .has_session_external_read(effective_session)
    }

    /// 统一路径权限判定（PA-080）：读/写工具一律经 `classify_path`。
    /// 返回 `(错误码, 消息)` 结构化信封：权限错误码（`requires_authorization` /
    /// `outside_workspace_write_denied` / `permission_denied`）作为顶层错误码透出，
    /// 前端授权 UI 可直接消费（consultant P1 修复）。
    pub(super) fn classify_workspace_path(
        &self,
        raw_path: &str,
        purpose: crate::path_permission::PathPurpose,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        use crate::path_permission::{PermissionErrorCode, PermissionZone};
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let root = self.resolved_workspace_root(context, ws_id)?;
        let tmp_dirs = self.controlled_tmp_dirs(&root, ws_id);
        let external_read = if self.allow_external_read(context) {
            crate::path_permission::ExternalRead::Allow
        } else {
            crate::path_permission::ExternalRead::Deny
        };
        // 依次对 root + 各受控 tmp 区域判定：命中任一即放行（组件级比较，无 IO 副作用）。
        // 全部未命中时，最后一次判定的错误码（requires_authorization / outside_workspace_write_denied）透出。
        let mut last_error: Option<(String, String)> = None;
        let mut zones = vec![root.clone()];
        zones.extend(tmp_dirs.iter().cloned());
        let allow_global_skill_symlink_escape = context
            .dispatch_context
            .as_ref()
            .and_then(|dc| dc.execution_policy.as_ref())
            .is_none_or(|p| p.allow_global_skill_symlink_escape);
        let strict_checker = (!allow_global_skill_symlink_escape).then(|| {
            crate::path_permission::PathPermissionChecker::with_default()
                .with_global_skill_symlink_escape(false)
        });
        let active_checker = strict_checker.as_ref().unwrap_or(&self.path_checker);
        for zone_root in &zones {
            let tmp = zone_root.join(".tmp");
            match active_checker.classify_with_options(
                raw_path,
                &root,
                &tmp,
                &self.authorize_store,
                purpose,
                external_read,
            ) {
                Ok(permission) => {
                    if matches!(
                        permission.zone,
                        PermissionZone::WorkspaceRoot
                            | PermissionZone::ControlledTmp
                            | PermissionZone::TrustedSkillRoot
                    ) {
                        if purpose == crate::path_permission::PathPurpose::Write {
                            Self::enforce_allowed_write_scopes(
                                &permission.canonical,
                                &root,
                                permission.zone,
                                context,
                            )?;
                        } else {
                            let lexical = {
                                let raw = Path::new(raw_path);
                                if raw.is_absolute() { raw.to_path_buf() } else { root.join(raw) }
                            };
                            Self::enforce_skill_read_policy(
                                &lexical,
                                &permission.canonical,
                                &root,
                                context,
                            )?;
                        }
                        return Ok(permission.canonical);
                    }
                    // AuthorizedExternal 放行。注意：写边界由 `path_permission::classify` 按
                    // ADR 0029 的授权作用域把关——只有 read-write 授权才会在 Write 判定下
                    // 返回 AuthorizedExternal；只读授权在 classify 内即被拒绝。
                    if permission.zone == PermissionZone::AuthorizedExternal {
                        if purpose == crate::path_permission::PathPurpose::Write {
                            Self::enforce_allowed_write_scopes(
                                &permission.canonical,
                                &root,
                                permission.zone,
                                context,
                            )?;
                        }
                        return Ok(permission.canonical);
                    }
                }
                Err(error) => {
                    let code = match error.code {
                        PermissionErrorCode::RequiresAuthorization => "requires_authorization",
                        PermissionErrorCode::OutsideWorkspaceWriteDenied => {
                            "outside_workspace_write_denied"
                        }
                        PermissionErrorCode::PermissionDenied => "permission_denied",
                    };
                    last_error = Some((code.to_string(), error.message));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            (
                "permission_denied".to_string(),
                "路径权限判定失败。".to_string(),
            )
        }))
    }


    /// 子智能体/队友工作区写域硬拦截（`write_scope_denied`）。
    ///
    /// - `None`：继承父工作区全写权限（向后兼容）；
    /// - `Some([])`：严格只读，拒绝所有写入（含 `.tmp` 与外部授权）；
    /// - `Some([...])`：仅允许写入匹配工作区相对路径组件前缀的文件 + 受控 `.tmp`，
    ///   并拒绝借宿主 `AuthorizedExternal` 绕过。
    fn enforce_allowed_write_scopes(
        canonical: &Path,
        root: &Path,
        zone: crate::path_permission::PermissionZone,
        context: &ToolExecutionContext,
    ) -> Result<(), (String, String)> {
        use crate::path_permission::PermissionZone;
        let Some(scopes) = context.allowed_write_scopes.as_deref() else {
            return Ok(());
        };
        if scopes.is_empty() {
            return Err((
                "write_scope_denied".to_string(),
                "当前子智能体处于严格只读模式（write_scopes=[]），禁止所有写入操作。".to_string(),
            ));
        }
        if zone == PermissionZone::AuthorizedExternal {
            return Err((
                "write_scope_denied".to_string(),
                "当前子智能体受写域白名单约束，禁止通过宿主外部路径授权绕过写域边界。".to_string(),
            ));
        }
        if zone == PermissionZone::ControlledTmp {
            let canonical_root = normalize_if_verbatim(&std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
            if let Ok(rel) = canonical
                .strip_prefix(&canonical_root)
                .or_else(|_| canonical.strip_prefix(root))
            {
                if rel.starts_with(Path::new(".tmp/worktrees")) {
                    return Err((
                        "write_scope_denied".to_string(),
                        "禁止跨界写入隔离 Worktree 目录（.tmp/worktrees）。".to_string(),
                    ));
                }
            }
            return Ok(());
        }
        if zone != PermissionZone::WorkspaceRoot {
            return Err((
                "write_scope_denied".to_string(),
                format!(
                    "目标路径 `{}` 不在允许的工作区写域 {:?} 内，已拒绝写入。",
                    canonical.display(),
                    scopes
                ),
            ));
        }
        let canonical_root = normalize_if_verbatim(&std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
        let rel = canonical
            .strip_prefix(&canonical_root)
            .or_else(|_| canonical.strip_prefix(root))
            .map_err(|_| {
                (
                    "write_scope_denied".to_string(),
                    format!(
                        "目标路径 `{}` 无法解析为工作区相对路径，已拒绝写入。",
                        canonical.display()
                    ),
                )
            })?;
        // 受控 .tmp（位于工作区根下）在非空写域下允许写入临时文件，但显式禁止篡改 .tmp/worktrees。
        if rel.starts_with(Path::new(".tmp/worktrees")) {
            return Err((
                "write_scope_denied".to_string(),
                "禁止跨界写入隔离 Worktree 目录（.tmp/worktrees）。".to_string(),
            ));
        }
        if rel.starts_with(Path::new(".tmp")) {
            return Ok(());
        }
        // 匹配语义收口到 `write_scope_match` 单源（支持结尾 `/**`，与回合后置 git 校验同源）。
        let rel_text = rel.to_string_lossy().replace('\\', "/");
        if crate::write_scope_match::rel_path_matches_write_scopes(&rel_text, scopes) {
            return Ok(());
        }
        Err((
            "write_scope_denied".to_string(),
            format!(
                "目标路径 `{}` 不在允许的写域 {:?} 内，已拒绝写入。",
                rel.display(),
                scopes
            ),
        ))
    }

    /// 严格只读模式（`write_scopes=[]`）下禁止执行可能改写工作区的命令类工具。
    pub(super) fn deny_if_strict_readonly_write_scope(
        tool_name: &str,
        context: &ToolExecutionContext,
        action_label: &str,
    ) -> Option<ToolResult> {
        if context
            .allowed_write_scopes
            .as_deref()
            .is_some_and(<[String]>::is_empty)
        {
            Some(error_result(
                tool_name,
                "write_scope_denied",
                format!(
                    "当前子智能体处于严格只读模式（write_scopes=[]），禁止通过 {action_label} 修改工作区。"
                ),
                Some("如需运行命令，请声明允许的写域或启用 use_worktree 隔离。".to_string()),
            ))
        } else {
            None
        }
    }

    pub(super) fn prepare_workspace_file_path(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        use crate::path_permission::PathPurpose;
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err(("invalid_path".to_string(), "文件路径不能为空。".to_string()));
        }

        // PA-080：写路径统一经 classify_path(Write)，workspace 外写返回
        // `outside_workspace_write_denied`；写新文件复用"最近存在祖先 + 后缀组件校验"语义。
        self.classify_workspace_path(trimmed, PathPurpose::Write, context, ws_id)
    }

    pub(super) fn resolve_workspace_entry(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let trimmed = if raw_path.trim().is_empty() {
            "."
        } else {
            raw_path.trim()
        };
        match self.canonicalize_workspace_target(trimmed, context, ws_id) {
            Ok(canonical) => Ok(canonical),
            Err(primary_error) => match self.try_repair_file_path(trimmed, context, ws_id) {
                Ok(Some(repaired)) => Ok(repaired),
                Ok(None) => Err(primary_error),
                Err(repair_error) => Err(repair_error),
            },
        }
    }

    pub(super) fn resolve_workspace_dir(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let trimmed = if raw_path.trim().is_empty() {
            "."
        } else {
            raw_path.trim()
        };
        let canonical = self.canonicalize_workspace_target(trimmed, context, ws_id)?;
        if !canonical.is_dir() {
            return Err((
                "invalid_path".to_string(),
                format!(
                    "目标不是目录：{}。",
                    self.display_resolved_workspace_relative(&canonical, context, ws_id)
                ),
            ));
        }

        Ok(canonical)
    }
}

impl ToolRouter {
    /// Run 命令 cwd 专用解析（PA-080 修复，code-review P1-1）：cwd 必须是 workspace 根内或受控
    /// tmp 内，授权的外部目录不得作为命令工作目录（spec：`cwd` SHALL be inside the workspace
    /// root or the controlled tmp）。与 `resolve_workspace_dir` 的差异：不做 Read 授权回退，
    /// 外部目录一律拒绝（`outside_workspace_write_denied` 语义）。
    pub(super) fn resolve_workspace_dir_for_execution(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        use crate::path_permission::PathPurpose;
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let trimmed = if raw_path.trim().is_empty() {
            "."
        } else {
            raw_path.trim()
        };
        // 命令 cwd 校验只守工作区边界，不受子目录写域白名单阻塞（文件写仍经写域拦截 + 回合后 git 检测）。
        let mut cwd_ctx = context.clone();
        cwd_ctx.allowed_write_scopes = None;
        let canonical =
            self.classify_workspace_path(trimmed, PathPurpose::Write, &cwd_ctx, ws_id)?;
        if !canonical.is_dir() {
            return Err((
                "invalid_cwd".to_string(),
                format!(
                    "目标不是目录：{}。",
                    self.display_resolved_workspace_relative(&canonical, context, ws_id)
                ),
            ));
        }
        Ok(canonical)
    }

    pub(super) fn canonicalize_workspace_target(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        use crate::path_permission::PathPurpose;
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let root = self.canonical_resolved_root(context, ws_id)?;
        let input = PathBuf::from(raw_path);
        let candidate = if input.is_absolute() {
            input
        } else {
            let base_root = self.resolved_workspace_root(context, ws_id)?;
            base_root.join(raw_path)
        };
        let canonical = match candidate.canonicalize() {
            Ok(value) => value,
            Err(error) => {
                // PA-080（Windows B 类修复）：`..` 越过 root 的逃逸路径在 Windows 上
                // canonicalize 直接失败（越过卷根或逃逸目标不存在），使下方逃逸判定分支
                // 不可达而误落 invalid_path。先做词法逃逸判定：词法折叠后已不在 root 内 →
                // 按 PA-080 意图返回 requires_authorization（宿主审批语义），不吞成 invalid_path。
                if !self.allow_external_read(context) && !lexically_within_root(&root, &candidate) {
                    let display = candidate.display().to_string();
                    return Err((
                        "requires_authorization".to_string(),
                        format!(
                            "读取路径 {display} 位于工作区之外且未获得授权，需要用户显式授权后才能读取。"
                        ),
                    ));
                }
                return Err((
                    "invalid_path".to_string(),
                    format!("无法解析路径 {raw_path}：{error}"),
                ));
            }
        };

        // 同一 Windows 前缀问题（安全面，但与既有意图一致）：`root` 来自
        // `canonical_resolved_root`（已归一为 plain），而 `canonical` 是 `canonicalize()` 的原始
        // 输出（Windows 带 `\\?\`）。不归一的话工作区内路径会被误判为越界，白白落到下面的
        // 授权分支（`classify_workspace_path` 内部会再归一，所以历史上"看起来还能放行"，
        // 但语义上不该走到这里）。两侧统一形态后再判定；Linux 无前缀 ⇒ 恒等。
        let root_for_within = normalize_if_verbatim(&root);
        let canonical_for_within = normalize_if_verbatim(&canonical);
        if !is_within_root(&root_for_within, &canonical_for_within) {
            // PA-080：workspace 外读 → 授权清单命中放行（classify_path(Read) 判定），
            // 未命中返回 `requires_authorization` 结构化错误。
            let display = canonical.display().to_string();
            return self
                .classify_workspace_path(&display, PathPurpose::Read, context, ws_id)
                .map_err(|(code, message)| {
                    if code == "requires_authorization" || code == "skill_disallowed_by_policy" {
                        (code, message)
                    } else {
                        (code, format!("只允许访问当前工作区内的相对路径。{message}"))
                    }
                });
        }

        // **返回形态必须与改动前一致（plain 归一形态）**：改动前这类"工作区内路径"走的是上方
        // `classify_workspace_path` 分支，返回的是 `permission.canonical`（已归一为 plain）。
        // 若这里直接返回 `canonicalize()` 的原始 verbatim 形态，下游的相对化
        // （`display_resolved_workspace_relative` 的 `path.strip_prefix(plain_root)`）会失配，
        // 退化成绝对路径、再经 `replace('\\', "/")` 变成 `//?/C:/...` —— Windows 上
        // `search_text` 的路径契约（workspace 相对）就是这样被打破的。
        // 结论：**边界判定用归一形态（保留 Windows 修复），返回值用归一形态（保持对外语义）**。
        let plain_canonical = normalize_if_verbatim(&canonical);
        Self::enforce_skill_read_policy(&candidate, &plain_canonical, &root_for_within, context)?;
        Ok(plain_canonical)
    }

    /// 技能读路径门禁（Preset Subagent Phase 1）：当 `ExecutionPolicy` 配置了技能白/黑名单时，
    /// 拦截通过文件读取工具直接读取被禁技能的 `SKILL.md` 及同目录文件。
    pub(super) fn enforce_skill_read_policy(
        lexical: &Path,
        canonical: &Path,
        root: &Path,
        context: &ToolExecutionContext,
    ) -> Result<(), (String, String)> {
        let Some(policy) = context
            .dispatch_context
            .as_ref()
            .and_then(|dc| dc.execution_policy.as_ref())
            .filter(|p| p.has_skill_restrictions())
        else {
            return Ok(());
        };
        if let Some((skill_dir, folder_name)) =
            crate::path_permission::skill_target_from_trusted_skill_path(
                lexical,
                canonical,
                Some(root),
                policy.allow_global_skill_symlink_escape,
            )
        {
            if !policy.is_skill_allowed(&folder_name) {
                return Err((
                    "skill_disallowed_by_policy".to_string(),
                    format!("当前会话执行策略不允许读取技能 `{folder_name}` 的文件。"),
                ));
            }
            let skill_md = skill_dir.join(crate::path_permission::SKILL_BODY_FILE_NAME);
            if let Some(fm_name) =
                crate::workspace_hotloader::skill_name_from_frontmatter_prefix(&skill_md)
            {
                if !policy.is_skill_allowed(&fm_name) {
                    return Err((
                        "skill_disallowed_by_policy".to_string(),
                        format!("当前会话执行策略不允许读取技能 `{fm_name}` 的文件。"),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn canonical_resolved_root(
        &self,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<PathBuf, (String, String)> {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let raw_root = self.resolved_workspace_root(context, ws_id)?;
        let canonical = raw_root.canonicalize().unwrap_or(raw_root);
        Ok(crate::path_permission::normalize_canonical(
            &canonical,
        ))
    }

    pub(super) fn canonical_workspace_root(&self) -> PathBuf {
        self.canonical_resolved_root(&ToolExecutionContext::default(), None)
            .unwrap_or_else(|_| self.workspace_root.clone())
    }

    pub(super) fn display_workspace_relative(&self, path: &Path) -> String {
        self.display_resolved_workspace_relative(path, &ToolExecutionContext::default(), None)
    }

    #[expect(clippy::map_unwrap_or, reason = "保持 map + unwrap_or 链式表达式以确保类型推导与可读性")]
    pub(super) fn display_resolved_workspace_relative(
        &self,
        path: &Path,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> String {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let root = self
            .canonical_resolved_root(context, ws_id)
            .unwrap_or_else(|_| self.canonical_workspace_root());
        // 兜底：调用方若传入 verbatim 形态（Windows `\\\\?\\C:\\...`），先归一为 plain 再相对化，
        // 否则 `strip_prefix(plain_root)` 必然失配 → 输出绝对路径且前缀被转成 `//?/` 的怪形态。
        // Linux 无前缀 ⇒ 归一返回入参的 owned 副本（形态不变），行为零变化。
        let normalized_path = normalize_if_verbatim(path);
        let path = normalized_path.as_path();
        path.strip_prefix(&root)
            .ok()
            .map(|value| {
                let display = value.display().to_string().replace('\\', "/");
                if display.is_empty() {
                    ".".to_string()
                } else {
                    display
                }
            })
            .unwrap_or_else(|| path.display().to_string().replace('\\', "/"))
    }

    #[expect(clippy::manual_let_else, reason = "保持既有控制流分支结构以提高错误与回退路径可读性")]
    pub(super) fn try_repair_file_path(
        &self,
        raw_path: &str,
        context: &ToolExecutionContext,
        workspace_id: Option<&str>,
    ) -> Result<Option<PathBuf>, (String, String)> {
        let ws_id = workspace_id.or(context.workspace_id.as_deref());
        let normalized_raw_path = raw_path
            .trim()
            .trim_end_matches(['/', '\\'])
            .replace('\\', "/");
        let raw_path_object = Path::new(raw_path);
        let file_name = raw_path_object
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "." && *value != "..");

        let Some(file_name) = file_name else {
            return Ok(None);
        };

        let root = self.canonical_resolved_root(context, ws_id)?;
        let mut files = Vec::new();
        if collect_files_recursively(&root, &mut files, MAX_PATH_REPAIR_SEARCH_FILES).is_err() {
            return Ok(None);
        }

        let exact_name_matches = files
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case(file_name))
            })
            .cloned()
            .collect::<Vec<_>>();

        match exact_name_matches.len() {
            0 => {}
            1 => return Ok(exact_name_matches.into_iter().next()),
            _ => {
                let candidates = exact_name_matches
                    .iter()
                    .take(5)
                    .map(|path| self.display_resolved_workspace_relative(path, context, ws_id))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err((
                    "invalid_path".to_string(),
                    format!(
                        "无法解析路径 {raw_path}：工作区内发现多个同名文件 {candidates}，请提供更精确的相对路径。"
                    ),
                ));
            }
        }

        let stem_matches = files
            .iter()
            .filter(|path| {
                let relative = match path.strip_prefix(&root) {
                    Ok(value) => value,
                    Err(_) => return false,
                };
                let relative_without_extension = relative
                    .parent().map_or_else(|| PathBuf::from(relative.file_stem().unwrap_or_default()), |parent| parent.join(relative.file_stem().unwrap_or_default()));

                relative_without_extension
                    .display()
                    .to_string()
                    .replace('\\', "/")
                    .eq_ignore_ascii_case(&normalized_raw_path)
                    || path
                        .file_stem()
                        .and_then(|value| value.to_str())
                        .is_some_and(|value| value.eq_ignore_ascii_case(file_name))
            })
            .cloned()
            .collect::<Vec<_>>();

        match stem_matches.len() {
            0 => Ok(None),
            1 => Ok(stem_matches.into_iter().next()),
            _ => {
                let candidates = stem_matches
                    .iter()
                    .take(5)
                    .map(|path| self.display_resolved_workspace_relative(path, context, ws_id))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err((
                    "invalid_path".to_string(),
                    format!(
                        "无法解析路径 {raw_path}：工作区内发现多个缺扩展名候选文件 {candidates}，请提供更精确的相对路径。"
                    ),
                ))
            }
        }
    }
}

pub(super) fn truncate_preview(content: &str, max_chars: usize) -> String {
    let preview = content.chars().take(max_chars).collect::<String>();
    if content.chars().count() > max_chars {
        format!(
            "{preview}\n\n[内容已截断，当前仅展示前 {max_chars} 个字符]"
        )
    } else {
        preview
    }
}

pub(super) fn is_within_root(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
}

/// 把「Windows verbatim 前缀形态」的路径归一为 plain 形态；**无前缀时原样返回（恒等）**。
///
/// 为什么要收口成一个函数：`Path::starts_with` 是**逐组件**比较，
/// Windows 上 `\\?\C:\a` 的首组件是 `Prefix(VerbatimDisk("C"))`，而 `C:\a` 是
/// `Prefix(Disk("C"))` —— 两者不相等，于是「canonicalize 出来的 verbatim 路径」与
/// 「会话里已归一（`workspace::normalize_workspace_root` 剥掉 `\\?\`）的 plain root」做
/// 前缀判定会**恒为假**。触达指令注入（`with_touched_instructions`）正是栽在这里：
/// 整段附加指令在 Windows 上静默消失且无任何报错。
///
/// 归一实现复用已存在的 [`crate::path_permission::normalize_canonical`]（同一套
/// `\\?\` / `\\?\UNC\` 剥离规则），不新增第二套规则。这里只加了一个**前缀守卫**：
/// 仅当路径字节以 `\\?\` 起时才调用归一（生产侧两个调用点传入的都是绝对路径：Linux 绝对
/// 路径必以 `/` 起，永不命中），其余情况直接返回 `PathBuf`。
/// 这样：
/// 1. Linux/macOS 上绝对路径必以 `/` 起，**永远不会**命中该前缀分支 ⇒ 恒等 ⇒ 行为零变化；
/// 2. 避免对非 UTF-8 路径走 `display()` 造成有损转换（`normalize_canonical` 内部用
///    `display().to_string()`，只在 Windows verbatim 场景才需要）；
/// 3. 判定只看字节前缀、**不调宿主 `Path::is_absolute()`**，因此 Windows 规则可以在 Linux 上
///    被镜像单测（与 `tui_dialog_wave39.rs` 的 `PathForms` 同一教训：宿主相关的判据没法跨平台验证）。
pub(super) fn normalize_if_verbatim(path: &Path) -> PathBuf {
    if path.as_os_str().as_encoded_bytes().starts_with(b"\\\\?\\") {
        crate::path_permission::normalize_canonical(path)
    } else {
        path.to_path_buf()
    }
}

/// 词法逃逸判定（Windows B 类修复）：canonicalize 失败时（如相对路径 `..` 越过卷根或
/// 逃逸目标不存在），Windows 上无法像 Linux 那样解析出 canonical 再做 `is_within_root`，
/// 导致逃逸判定分支不可达、误落 `invalid_path`。这里在 IO 失败分支用词法折叠兜底：
/// 折叠 `..` / `.` 组件（卷根之上钳制：`C:\..` 语义仍是 `C:\`），再做组件级前缀判定。
/// 判定前统一剥 `\\?\` 前缀（与 `canonical_resolved_root` 的 root 形式一致），避免
/// Prefix 组件（`\\?\C:` vs `C:`）不一致造成误判。
pub(super) fn lexically_within_root(root: &Path, candidate: &Path) -> bool {
    use crate::path_permission::normalize_canonical;

    #[derive(Clone, PartialEq, Debug)]
    enum FoldComponent {
        Prefix(String),
        RootDir,
        Normal(String),
    }

    fn fold_lexically(path: &Path) -> Vec<FoldComponent> {
        let mut folded: Vec<FoldComponent> = Vec::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    // 只折叠 Normal 组件；Prefix/RootDir 之上的 `..` 钳制
                    //（卷根之上不可再逃逸，`C:\..` 仍是 `C:\`）。
                    if let Some(FoldComponent::Normal(_)) = folded.last() {
                        folded.pop();
                    }
                }
                Component::Prefix(prefix) => folded.push(FoldComponent::Prefix(
                    prefix.as_os_str().to_string_lossy().to_string(),
                )),
                Component::RootDir => folded.push(FoldComponent::RootDir),
                Component::Normal(part) => folded.push(FoldComponent::Normal(
                    part.to_string_lossy().to_string(),
                )),
            }
        }
        folded
    }

    let root_folded = fold_lexically(&normalize_canonical(root));
    let candidate_folded = fold_lexically(&normalize_canonical(candidate));
    if candidate_folded.len() < root_folded.len() {
        return false;
    }
    for (index, root_part) in root_folded.iter().enumerate() {
        let candidate_part = &candidate_folded[index];
        let equal = match (root_part, candidate_part) {
            (FoldComponent::Prefix(left), FoldComponent::Prefix(right))
            | (FoldComponent::Normal(left), FoldComponent::Normal(right)) => {
                if cfg!(windows) {
                    left.eq_ignore_ascii_case(right)
                } else {
                    left == right
                }
            }
            (left, right) => left == right,
        };
        if !equal {
            return false;
        }
    }
    true
}

pub(super) fn preview_text(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        let preview = text.chars().take(max_chars).collect::<String>();
        format!("{}...(+{} chars)", preview, count - max_chars)
    }
}

pub(super) fn collect_files_recursively(
    dir: &Path,
    files: &mut Vec<PathBuf>,
    max_files: usize,
) -> std::io::Result<()> {
    if files.len() >= max_files {
        return Ok(());
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if should_skip_dir(&path) {
                continue;
            }
            collect_files_recursively(&path, files, max_files)?;
            if files.len() >= max_files {
                break;
            }
        } else if path.is_file() {
            files.push(path);
            if files.len() >= max_files {
                break;
            }
        }
    }

    Ok(())
}

pub(super) fn should_skip_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|value| value.to_str()),
        Some(".git" | "node_modules" | "target" | "dist" | "build")
    )
}

pub(super) fn unique_paths(paths: Vec<String>) -> Vec<String> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.iter().any(|existing| existing == &path) {
            unique.push(path);
        }
    }
    unique
}

/// Validate a path glob with the same globset settings the `SearchEngine` uses. Malformed
/// patterns fail closed so callers can surface a structured error instead of a panic.
pub(super) fn compile_path_glob(pattern: &str) -> Result<(), String> {
    globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map(|_| ())
        .map_err(|error| format!("invalid glob `{pattern}`: {error}"))
}

/// Mirrors the `SearchEngine`'s glob semantics (design Decision 9): a pattern matches the
/// workspace-relative path or its basename, so `*.rs` matches files in any subdirectory. Used by
/// the file-root branches of `search_text`/`glob_files` and by the file-root post-filter.
/// 与 search.rs 保持一致：无 glob 元字符的模式按"路径子串过滤"回退（如 `.rs` 匹配
/// `src/tauri_adapter.rs`），避免被 globset 当作字面量点文件名导致 0 命中。
pub(super) fn glob_matches_path_or_basename(relative: &str, pattern: &str) -> bool {
    let matcher = globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .expect("path glob was validated up front")
        .compile_matcher();
    if matcher.is_match(relative) {
        return true;
    }
    let basename = relative.rsplit('/').next().unwrap_or(relative);
    if matcher.is_match(basename) {
        return true;
    }
    if !pattern
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '!'))
    {
        let lower_pattern = pattern.to_lowercase();
        if relative.to_lowercase().contains(&lower_pattern)
            || basename.to_lowercase().contains(&lower_pattern)
        {
            return true;
        }
    }
    false
}


#[cfg(test)]
mod write_scope_tests {
    use super::*;
    use super::super::*;
    use crate::dispatcher::DispatchContext;
    use crate::governed_executor::build_governed_executor;
    use crate::path_permission::{AuthorizeStore, PathPurpose};
    use serde_json::json;
    use std::sync::Arc;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pony_write_scope_{}_{}_{}",
            label,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn none_write_scopes_inherits_full_workspace_write() {
        let root = make_temp_dir("inherit");
        let router = ToolRouter::with_workspace_root(root.clone());
        let ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: None,
            ..Default::default()
        };
        let resolved = router
            .classify_workspace_path("src/lib.rs", PathPurpose::Write, &ctx, None)
            .expect("None scopes should allow workspace write");
        assert!(resolved.ends_with("src/lib.rs"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_write_scopes_denies_all_writes_and_allows_reads() {
        let root = make_temp_dir("readonly");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.rs"), "fn main() {}").unwrap();
        let router = ToolRouter::with_workspace_root(root.clone());
        let ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: Some(Vec::new()),
            ..Default::default()
        };
        let (code, _) = router
            .classify_workspace_path("src/app.rs", PathPurpose::Write, &ctx, None)
            .expect_err("empty scopes must deny workspace write");
        assert_eq!(code, "write_scope_denied");

        let (tmp_code, _) = router
            .classify_workspace_path(".tmp/scratch.txt", PathPurpose::Write, &ctx, None)
            .expect_err("empty scopes must also deny .tmp write");
        assert_eq!(tmp_code, "write_scope_denied");

        router
            .classify_workspace_path("src/app.rs", PathPurpose::Read, &ctx, None)
            .expect("read must still be allowed in strict read-only mode");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scoped_write_enforces_component_prefix_allows_tmp_and_blocks_sibling_prefix() {
        let root = make_temp_dir("prefix");
        std::fs::create_dir_all(root.join("src/foo")).unwrap();
        std::fs::create_dir_all(root.join("src/foobar")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/spec.rs"), "// test").unwrap();

        let router = ToolRouter::with_workspace_root(root.clone());
        let ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: Some(vec!["src/foo".to_string()]),
            ..Default::default()
        };

        router
            .classify_workspace_path("src/foo/mod.rs", PathPurpose::Write, &ctx, None)
            .expect("inside allowed prefix must succeed");
        router
            .classify_workspace_path(".tmp/scratch.txt", PathPurpose::Write, &ctx, None)
            .expect("controlled .tmp must be allowed for non-empty scopes");

        let (sibling_code, _) = router
            .classify_workspace_path("src/foobar/mod.rs", PathPurpose::Write, &ctx, None)
            .expect_err("sibling prefix src/foobar must be denied");
        assert_eq!(sibling_code, "write_scope_denied");

        let (tests_code, _) = router
            .classify_workspace_path("tests/spec.rs", PathPurpose::Write, &ctx, None)
            .expect_err("outside scope tests/ must be denied");
        assert_eq!(tests_code, "write_scope_denied");

        router
            .classify_workspace_path("tests/spec.rs", PathPurpose::Read, &ctx, None)
            .expect("reading outside write scope must remain allowed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scoped_write_blocks_authorized_external_bypass() {
        let root = make_temp_dir("ws_root");
        let external = make_temp_dir("ext_dir");
        let auth = Arc::new(AuthorizeStore::new());
        let ext_canonical = std::fs::canonicalize(&external).expect("canonicalize external");
        auth.grant_with_scope(ext_canonical, pony_protocol::path_auth::PathAuthorizationScope::ReadWrite)
            .expect("grant external rw");

        let router = ToolRouter::with_workspace_root(root.clone()).with_authorize_store(Arc::clone(&auth));
        let ext_target = external.join("escape.txt");

        let unrestricted_ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: None,
            ..Default::default()
        };
        router
            .classify_workspace_path(
                &ext_target.display().to_string(),
                PathPurpose::Write,
                &unrestricted_ctx,
                None,
            )
            .expect("unrestricted host context can use authorized external rw grant");

        let scoped_ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: Some(vec!["src".to_string()]),
            ..Default::default()
        };
        let (code, _) = router
            .classify_workspace_path(
                &ext_target.display().to_string(),
                PathPurpose::Write,
                &scoped_ctx,
                None,
            )
            .expect_err("scoped subagent must not bypass via AuthorizedExternal");
        assert_eq!(code, "write_scope_denied");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    fn governed_executor_propagates_allowed_write_scopes_end_to_end() {
        let root = make_temp_dir("governed_prop");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();

        let executor = build_governed_executor(Some(root.clone()), None);
        let dispatch_ctx = DispatchContext {
            session_id: Some("subagent-scope-e2e".to_string()),
            workspace_root: Some(root.display().to_string()),
            allowed_write_scopes: Some(vec!["src".to_string()]),
            ..Default::default()
        };
        let exec_ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            session_id: Some("subagent-scope-e2e".to_string()),
            dispatch_context: Some(dispatch_ctx),
            allowed_write_scopes: Some(vec!["src".to_string()]),
            ..Default::default()
        };

        let ok_call = ToolCall {
            call_id: Some("c1".to_string()),
            name: "workspace_write_file".to_string(),
            arguments: json!({ "path": "src/ok.rs", "content": "// allowed", "description": "write inside scope" }),
            plan: None,
        };
        let ok_res = executor.execute_with_context(&ok_call, &exec_ctx);
        assert_eq!(ok_res.status, "ok", "write inside scope failed: {}", ok_res.output);

        let denied_call = ToolCall {
            call_id: Some("c2".to_string()),
            name: "workspace_write_file".to_string(),
            arguments: json!({ "path": "tests/forbidden.rs", "content": "// denied", "description": "write outside scope" }),
            plan: None,
        };
        let denied_res = executor.execute_with_context(&denied_call, &exec_ctx);
        assert_ne!(denied_res.status, "ok");
        assert!(
            denied_res.output.contains("write_scope_denied"),
            "expected write_scope_denied, got: {}",
            denied_res.output
        );
        assert!(!root.join("tests/forbidden.rs").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_inside_write_scope_is_denied() {
        let root = make_temp_dir("dangling_symlink");
        std::fs::create_dir_all(root.join("src/foo")).unwrap();
        let outside_target = root.join("tests/escape_new.rs");
        std::os::unix::fs::symlink(&outside_target, root.join("src/foo/link.rs"))
            .expect("create dangling symlink");

        let router = ToolRouter::with_workspace_root(root.clone());
        let ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: Some(vec!["src/foo".to_string()]),
            ..Default::default()
        };
        let err = router
            .classify_workspace_path("src/foo/link.rs", PathPurpose::Write, &ctx, None)
            .expect_err("dangling symlink write must be denied");
        assert_eq!(err.0, "permission_denied");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scoped_write_blocks_other_worktree_under_dot_tmp_worktrees() {
        let root = make_temp_dir("wt_protect");
        std::fs::create_dir_all(root.join(".tmp/worktrees/other-agent/src")).unwrap();
        let router = ToolRouter::with_workspace_root(root.clone());
        let ctx = ToolExecutionContext {
            workspace_root: Some(root.clone()),
            allowed_write_scopes: Some(vec!["src".to_string()]),
            ..Default::default()
        };
        let (code, _) = router
            .classify_workspace_path(
                ".tmp/worktrees/other-agent/src/lib.rs",
                PathPurpose::Write,
                &ctx,
                None,
            )
            .expect_err(".tmp/worktrees must be denied to scoped subagents");
        assert_eq!(code, "write_scope_denied");
        let _ = std::fs::remove_dir_all(&root);
    }
}

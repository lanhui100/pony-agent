use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::skill_body::{trust_skill_file, SkillTrustRejection};

/// 指令文档候选文件名的**单一来源**（wave-58 契约 F3-3 / 审查缺陷 P1-4）。
///
/// 根层（宪法注入：`resolve_constitution*`）与触达层（`instruction_touch`）必须
/// 共用本常量，禁止任何模块再自带第二份字面量，否则同一目录在不同入口加载的
/// 文件会不一致。
///
/// **顺序语义（严格分段，不得重排）**：
/// - 前 3 项 = 基础候选（base），见 `CONSTITUTION_CANDIDATES`，按优先级从高到低；
/// - 后 2 项 = 同目录个人覆盖层（local overlay），见 `LOCAL_OVERLAY_CANDIDATES`；
///   覆盖层排在基础候选之后加载，因此在同一目录内具有更高优先级。
///
/// 本波**不改变**「同目录多候选首命中」语义（契约 D6）：每级目录先取基础候选
/// 首命中，再取覆盖层首命中；`AGENTS.md` 与 `CLAUDE.md` 共存的语义变更留给 wave-59 + ADR。
pub const INSTRUCTION_CANDIDATES: [&str; 5] = [
    // —— 基础候选（base），高 → 低 ——
    "AGENTS.md",
    "CLAUDE.md",
    // 项目级同时兼容 Claude Code 的 `.claude/CLAUDE.md` 布局。
    ".claude/CLAUDE.md",
    // —— local overlay 候选，高 → 低 ——
    "AGENTS.local.md",
    "CLAUDE.local.md",
];

/// 基础候选：引用 [`INSTRUCTION_CANDIDATES`] 前 3 项（保持既有常量名 / 类型 / 语义可用）。
///
/// 说明：const 上下文不支持范围切片（`Index` 尚未 const 稳定），故逐项引用；
/// 这样仍是「单一来源」，改动候选表只需改 [`INSTRUCTION_CANDIDATES`]。
const CONSTITUTION_CANDIDATES: [&str; 3] = [
    INSTRUCTION_CANDIDATES[0],
    INSTRUCTION_CANDIDATES[1],
    INSTRUCTION_CANDIDATES[2],
];

/// local overlay 候选：引用 [`INSTRUCTION_CANDIDATES`] 后 2 项。
const LOCAL_OVERLAY_CANDIDATES: [&str; 2] = [INSTRUCTION_CANDIDATES[3], INSTRUCTION_CANDIDATES[4]];

/// 技能元数据解析所需的正文前缀上限：YAML frontmatter 足够，禁止整文件入内存。
const SKILL_FRONTMATTER_READ_LIMIT: usize = 65_536;

/// 用户级（全局）根目录的环境变量覆盖入口。
pub const PONY_AGENT_HOME_ENV: &str = "PONY_AGENT_HOME";

/// 用户级「自定义技能根」列表的环境变量入口（路径分隔符分隔：unix `:` / windows `;`）。
///
/// 每项都是**技能根目录本身**（其下直接放各技能子目录），不会自动再拼 `skills/`。
/// 只扩充技能发现面，**不**参与宪法（`AGENTS.md` / `CLAUDE.md`）分层——宪法分层契约仍由
/// ADR 0045 的四个全局根冻结，避免新增全局指令层导致提示词基线漂移。
pub const PONY_AGENT_SKILL_DIRS_ENV: &str = "PONY_AGENT_SKILL_DIRS";

/// 指令与技能的作用域（用户级全局 / 项目级）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AgentScope {
    Global,
    Project,
}

impl AgentScope {
    /// 稳定短标签，用于提示词标注与缓存键。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

/// 文件元数据与指纹（用于判断是否需要重新读取与编译）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub path: PathBuf,
    pub mtime: Option<SystemTime>,
    pub file_size: u64,
    pub content_hash: u64, // FNV-1a 64-bit 快速内容校验
}

impl FileFingerprint {
    /// 完整读取（既有语义；仅用于已知小文件的调用方）。
    pub fn compute<P: AsRef<Path>>(path: P) -> Option<(Self, String)> {
        Self::compute_bounded(path, usize::MAX)
    }

    /// **有界读取**：最多读取 `limit` 字节，避免超大文件整份进入内存。
    ///
    /// 指纹里的 `file_size` 仍是文件真实大小，`content_hash` 只覆盖有界前缀；
    /// 因此超出前缀的变更由 `mtime + file_size` 兜底检测（与既有缓存语义一致）。
    ///
    /// B234：`take(limit)` 会把长度 > `limit` 的文件**恰好读满 `limit` 字节**，末尾多字节
    /// 字符可能被切裂 —— 因此「是否超限」是按真实 `file_size` 判定的，截断必须按
    /// `utf8_safe_prefix_len` 的边界回退结果执行（不得因 `bytes.len() == limit` 跳过回退）。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    pub fn compute_bounded<P: AsRef<Path>>(path: P, limit: usize) -> Option<(Self, String)> {
        let path = path.as_ref();
        let metadata = fs::metadata(path).ok()?;
        let mtime = metadata.modified().ok();
        let file_size = metadata.len();
        let file = fs::File::open(path).ok()?;
        let mut bytes: Vec<u8> = Vec::new();
        file.take(limit as u64).read_to_end(&mut bytes).ok()?;
        if (file_size as usize) > limit {
            // 内部非法字节序列 → fail-closed（保持既有语义：该文件不可作为候选）。
            let keep = utf8_safe_prefix_len(&bytes, limit.min(bytes.len())).ok()?;
            bytes.truncate(keep);
        }
        let content = String::from_utf8(bytes).ok()?;
        let content_hash = fnv1a_hash(content.as_bytes());

        Some((
            Self {
                path: path.to_path_buf(),
                mtime,
                file_size,
                content_hash,
            },
            content,
        ))
    }
}

pub fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3_u64);
    }
    hash
}

/// 热加载解析后的 Skill 摘要（支持 YAML Frontmatter 标准字段）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotloadedSkill {
    pub name: String,
    pub description: String,
    pub user_invocable: bool,
    pub allowed_tools: Vec<String>,
    pub disable_model_invocation: bool,
    pub model_invocable: bool,
    pub path: PathBuf,
    pub fingerprint: FileFingerprint,
    /// 该 Skill 来自用户级全局根目录还是当前工作区。
    pub scope: AgentScope,
    /// 注入排序权重（wave-42 契约字段，数值越小越先注入）。
    pub rank: u16,
}

/// 技能扫描被跳过（omitted）的原因枚举（wave-58 契约 D2 / F2-6）。
///
/// 存在的意义：把「静默消失」变成可观测标记 `omitted skill:<name> (<reason>)`，
/// 让模型与用户都能知道哪些技能存在但不可用、以及为什么不可用。
/// `as_str` 的输出是稳定契约字面量（测试与提示词直接消费），禁止随意改名。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SkillOmissionReason {
    /// 符号链接 / 路径逃逸出受信根。项目级根保持严格 canonical 包含判定（D1）。
    OutsideRoot,
    /// `SKILL.md` 超过 [`crate::skill_body::MAX_SKILL_BODY_BYTES`]（F2-5）。
    TooLarge,
    /// 同名技能在去重中败出（去重键见 D3：`frontmatter.name`，缺省回落目录名）。
    DuplicateName,
    /// 候选入口不是普通文件（悬空符号链接、目录、FIFO 等）。
    NotAFile,
    /// 技能明确配置为禁止模型直接调用（disable-model-invocation: true）。
    ModelInvocationDisabled,
}

impl SkillOmissionReason {
    /// 稳定 snake_case 标记（写入 `omitted skill:<name> (<reason>)` 与测试断言）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OutsideRoot => "outside_root",
            Self::TooLarge => "too_large",
            Self::DuplicateName => "duplicate_name",
            Self::NotAFile => "not_a_file",
            Self::ModelInvocationDisabled => "model_invocation_disabled",
        }
    }
}

/// 单条技能扫描跳过记录（wave-58 契约 F2-6）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillOmission {
    /// 技能名（D3 去重键：`frontmatter.name`，缺省回落目录名）。
    pub name: String,
    /// 跳过原因。
    pub reason: SkillOmissionReason,
    /// 触发跳过的候选路径（技能目录或其 `SKILL.md`）。
    pub path: PathBuf,
}

impl SkillOmission {
    /// 稳定可观测标记 `omitted skill:<name> (<reason>)`（契约 D2 / F2-6）。
    ///
    /// wave-58 L3-B F-1：`name` 来自不可信技能内容 / 目录名，必须转义后才可进入模型可见文本，
    /// 否则可伪造诊断行或段落标题。
    pub fn marker(&self) -> String {
        let name = sanitize_manifest_token(&self.name);
        let name = if name.is_empty() {
            sanitize_manifest_token(
                self
                    .path
                    .parent()
                    .and_then(|directory| directory.file_name())
                    .and_then(|folder| folder.to_str())
                    .unwrap_or_default(),
            )
        } else {
            name
        };
        // 额外硬化：名字里若内嵌诊断前缀（`omitted skill:`）会制造歧义诊断串，直接剔除。
        let name = name.replace("omitted skill:", "");
        let name = sanitize_manifest_token(&name);
        let name = if name.is_empty() {
            "unnamed-skill".to_string()
        } else {
            truncate_description(&name, MAX_SKILL_NAME_CHARS)
        };
        format!("omitted skill:{} ({})", name, self.reason.as_str())
    }
}

/// 技能扫描报告（wave-58 契约 F2-6 / D2）。
///
/// `skills` 是**可加载**的技能清单（必须已过 [`crate::skill_body::is_trusted_skill_file`]
/// 同一信任谓词），`omitted` 是被跳过的候选及其原因。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillScanReport {
    pub skills: Vec<HotloadedSkill>,
    pub omitted: Vec<SkillOmission>,
}

impl SkillScanReport {
    /// 全部 `omitted skill:<name> (<reason>)` 标记（供提示词 / 可观测面直接消费）。
    pub fn omission_markers(&self) -> Vec<String> {
        self.omitted.iter().map(SkillOmission::marker).collect()
    }
}

/// 指令注入预算上限（wave-42 契约桩）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionBudget {
    pub max_bytes: usize,
    pub max_source_bytes: usize,
}

impl Default for InstructionBudget {
    fn default() -> Self {
        Self {
            max_bytes: 65_536,
            max_source_bytes: 1_048_576,
        }
    }
}

/// 单层指令文档（用户级或项目级宪法文件）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstitutionLayer {
    pub scope: AgentScope,
    pub source_path: PathBuf,
    pub content: String,
    pub fingerprint: FileFingerprint,
}

/// 宪法文件内容缓存（可能由多个层级组成：全局层在前，项目层在后）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstitutionCache {
    /// 有界读取得到的层（去重前、读取顺序）。渲染阶段的去重/预算决策不写回缓存。
    pub layers: Vec<ConstitutionLayer>,
    /// **去重前全部来源**的读取状态快照。命中校验必须覆盖每个来源，
    /// 否则被去重丢弃的同文来源、以及读取失败后恢复的来源都将永远不可见。
    sources: Vec<ConstitutionSourceSnapshot>,
    /// 生成缓存时的单文件读取上限；上限变化意味着已读正文可能被提前截短，必须重读。
    max_source_bytes: usize,
}

/// 单个宪法来源的读取状态快照（缓存身份 + 预算判定输入）。
///
/// 命中语义（诚实假设）：成功读取且 `mtime + file_size` 均未变化的来源视为未变更；
/// 「同尺寸 + 同 mtime 的原地成功改写」不在本波检测范围（需逐次内容哈希比对）。
/// 反之，任一来源**读取失败**都会把 `read_ok` 记为 false，并使整份缓存 miss：
/// 即使权限/文件恢复后 mtime 与 size 完全不变，下次调用也必然重试读盘。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConstitutionSourceSnapshot {
    scope: AgentScope,
    path: PathBuf,
    mtime: Option<SystemTime>,
    file_size: u64,
    /// 是否成功读取并解码正文（false → 缓存永不命中，强制重试）。
    read_ok: bool,
    /// 单文件是否超过 `max_source_bytes`（正文只保留首部，最高优先级层截断保留）。
    oversized: bool,
    /// 有界读取到的正文（oversized 时为文件首部，按 UTF-8 边界安全截断）。
    content: String,
    content_hash: u64,
}

impl ConstitutionSourceSnapshot {
    /// 有界读取来源：最多读 `max_source_bytes + 1` 字节以判定是否超限，
    /// 避免超大文件整份进入内存。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    fn capture(scope: AgentScope, path: &Path, max_source_bytes: usize) -> Self {
        let metadata = fs::metadata(path).ok();
        let mtime = metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok());
        let file_size = metadata.map_or(0, |metadata| metadata.len());

        let mut read_ok = false;
        let mut oversized = false;
        let mut content = String::new();
        if let Ok(file) = fs::File::open(path) {
            let mut bytes: Vec<u8> = Vec::new();
            let limit = (max_source_bytes as u64).saturating_add(1);
            if file.take(limit).read_to_end(&mut bytes).is_ok() {
                oversized = bytes.len() > max_source_bytes;
                if oversized {
                    // B234：只有尾部被截断的残缺序列才回退到字符边界；内部非法 UTF-8
                    // 保持 `read_ok = false`（下方 `from_utf8` 失败即 fail-closed）。
                    if let Ok(keep) = utf8_safe_prefix_len(&bytes, max_source_bytes) {
                        bytes.truncate(keep);
                    }
                }
                if let Ok(decoded) = String::from_utf8(bytes) {
                    read_ok = true;
                    content = decoded;
                }
            }
        }

        Self {
            scope,
            path: path.to_path_buf(),
            mtime,
            file_size,
            read_ok,
            oversized,
            content_hash: fnv1a_hash(content.as_bytes()),
            content,
        }
    }

    fn to_layer(&self) -> ConstitutionLayer {
        ConstitutionLayer {
            scope: self.scope,
            source_path: self.path.clone(),
            content: self.content.clone(),
            fingerprint: FileFingerprint {
                path: self.path.clone(),
                mtime: self.mtime,
                file_size: self.file_size,
                content_hash: self.content_hash,
            },
        }
    }

    /// 当前磁盘元数据是否与快照一致（来源被删除也视为不一致）。
    fn metadata_matches(&self) -> bool {
        match fs::metadata(&self.path) {
            Ok(metadata) => {
                self.file_size == metadata.len() && self.mtime == metadata.modified().ok()
            }
            Err(_) => false,
        }
    }
}

/// 取字节序列中不超过 `max_bytes` 的 UTF-8 安全前缀长度（不切裂多字节字符）。
///
/// B234：原实现只在 `bytes.len() > max_bytes` 时才有机会回退，且只探测 `bytes[max_bytes]`。
/// 但**有界读取本身可能恰好读满上限并把多字节字符切裂**（`take(limit)` 后的切片末尾就是
/// 残缺字符的前缀字节），此时 `bytes.len() == max_bytes`，末尾仍是非法序列 —— 旧实现直接
/// 返回 `max_bytes`，调用方的 `String::from_utf8` 随即失败，整个技能被静默丢弃
/// （表现为 `skill_load` 报 `unknown_skill`，见 B234 现场）。
///
/// 判定口径：
/// - 返回 `Ok(n)`：`bytes[..n]` 是不超过 `max_bytes` 的最长合法 UTF-8 前缀（`n ≤ max_bytes`）；
///   `bytes[n..]` 要么为空，要么只是被截断的**尾部**多字节序列（`error_len() == None`）。
/// - 返回 `Err(_)`：切片内部存在**非法字节序列**（`error_len() == Some(_)`），
///   不得当成「截断产物」静默接受，调用方须 fail-closed。
fn utf8_safe_prefix_len(bytes: &[u8], max_bytes: usize) -> Result<usize, usize> {
    let end = max_bytes.min(bytes.len());
    match std::str::from_utf8(&bytes[..end]) {
        Ok(_) => Ok(end),
        Err(error) => match error.error_len() {
            // 尾部多字节序列被截断：回退到最近的字符边界。
            None => Ok(error.valid_up_to()),
            // 内部非法序列：fail-closed（返回首个非法字节位置供诊断）。
            Some(_) => Err(error.valid_up_to()),
        },
    }
}

/// 会话级已固化的静态基线（用于保障历史 KV Cache 不被截断冲刷）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBaselineSnapshot {
    pub constitution_hash: u64,
    pub constitution_content: String,
    pub skills_hash: u64,
    pub skills: Vec<HotloadedSkill>,
    /// 固化基线时使用的注入预算（wave-42 契约字段）。
    pub budget: InstructionBudget,
}

/// 会话首轮请求头快照（对齐 DSH `request/header`）：固化首轮模型/协议与工具名列表，
/// 跨重启恢复时可检测前缀漂移。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRequestHeaderSnapshot {
    pub model: String,
    pub protocol: String,
    pub tool_names: Vec<String>,
}

/// 针对会话的增量规则变更记录（DSH 风格的 Append-Only 变动事件）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDeltaUpdate {
    pub constitution_changed: bool,
    pub updated_constitution_summary: Option<String>,
    pub added_or_updated_skills: Vec<HotloadedSkill>,
    pub removed_skill_names: Vec<String>,
}

/// 会话基线注册表的容量上限（Wave-58 F2-7，Lead 裁决 1024）。
///
/// 背景：`session_baselines` 原为无界 `HashMap`，子代理会话 ID 每次新建，长驻进程会无界增长。
/// 超限后按 LRU 淘汰；淘汰一律输出 `[pony-agent][hotloader]` 结构化诊断，**可观测而非静默**，
/// 且被淘汰会话下一轮会以 notice 明确告知「前缀已 re-baseline」（不静默改写）。
pub const MAX_SESSION_BASELINES: usize = 1024;

/// 会话基线表（Wave-58 F2-7）：`session_id -> (快照, 已固化前缀字节, 最近使用序号)`。
///
/// LRU 写法与 `tools.rs` 的 `TouchedInstructionMemory` 对齐（单调 `sequence` + `last_used`
/// 最小者先淘汰），避免引入额外依赖。
/// 会话基线复合键（wave-58 L3-B F-2）：`(canonical workspace root, session_id)`。
///
/// 只按 `session_id` 分桶会让「同一 session 换绑工作区」整体回放旧工作区前缀（跨工作区串味），
/// 因此 workspace 必须参与键；同一 session 同一 workspace 时行为与既有实现完全一致。
type SessionBaselineKey = (String, String);

#[derive(Debug, Default)]
struct SessionBaselineRegistry {
    entries: HashMap<SessionBaselineKey, SessionBaselineEntry>,
    /// 单调递增访问序号（LRU 淘汰依据）。
    sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionBaselineEntry {
    snapshot: SessionBaselineSnapshot,
    /// 首轮固化时使用的技能清单预算（wave-58 D5' / L3-裁决 A）。
    ///
    /// 回放时必须与本次传入的预算比对：预算变化（如 provider 窗口切换）不能用旧清单字节，
    /// 而要用**基线内容**按新预算重渲染。
    catalog_budget: SkillCatalogBudget,
    /// 首轮扫描期的 omitted 诊断（wave-58 L3-B F-3）：预算变化触发重渲染时必须回放同一份标记，
    /// 否则该轮 `outside_root` / `too_large` / `duplicate_name` 会静默消失。
    omitted: Vec<SkillOmission>,
    /// 首轮固化的**渲染结果**字节（回放即返回它，保证第 2 轮起前缀字节级不变）。
    prefix: String,
    /// 最近一次访问（读或写）时的访问序号。
    last_used: u64,
    /// L3-8：会话压缩纪元标记（与 `session_prefix_freeze` 对齐，变更时刷新基线）。
    #[serde(default)]
    last_compacted_trace_turn_id: Option<String>,
    /// L3-8：最近一次命中该基线时的 `turn_count`（用于检测回退 rewind）。
    #[serde(default)]
    last_seen_turn_count: Option<usize>,
}

impl SessionBaselineRegistry {
    /// 触发一次访问并返回当前序号（饱和递增，永不 panic）。
    fn tick(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// 读取基线条目并标记该会话为最近使用；不存在时返回 `None`（复合键：workspace + session）。
    fn touch_entry(&mut self, key: &SessionBaselineKey) -> Option<SessionBaselineEntry> {
        let now = self.tick();
        let entry = self.entries.get_mut(key)?;
        entry.last_used = now;
        Some(entry.clone())
    }

    /// 写入基线并做 LRU 淘汰（刚写入的条目永不作为淘汰对象）。
    #[expect(clippy::too_many_arguments, reason = "baseline entry mirrors persisted schema fields")]
    fn insert_entry(
        &mut self,
        key: SessionBaselineKey,
        snapshot: SessionBaselineSnapshot,
        catalog_budget: SkillCatalogBudget,
        omitted: Vec<SkillOmission>,
        prefix: String,
        last_compacted_trace_turn_id: Option<String>,
        last_seen_turn_count: Option<usize>,
    ) {
        let now = self.tick();
        let protected = key.clone();
        self.entries.insert(
            key,
            SessionBaselineEntry {
                snapshot,
                catalog_budget,
                omitted,
                prefix,
                last_used: now,
                last_compacted_trace_turn_id,
                last_seen_turn_count,
            },
        );
        self.evict_overflow(&protected);
    }

    fn record_turn_count(&mut self, key: &SessionBaselineKey, turn_count: usize) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_seen_turn_count = Some(turn_count);
        }
    }

    /// 容量超限时淘汰最久未使用的条目（Wave-58 F2-7）：逐条输出结构化诊断。
    fn evict_overflow(&mut self, protected: &SessionBaselineKey) {
        while self.entries.len() > MAX_SESSION_BASELINES {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(key, _)| *key != protected)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            let evicted = self.entries.remove(&oldest);
            eprintln!(
                "[pony-agent][hotloader] session baseline evicted: workspace={} session={} reason=lru_capacity cap={MAX_SESSION_BASELINES} last_used={}",
                oldest.0,
                oldest.1,
                evicted.map(|entry| entry.last_used).unwrap_or_default()
            );
        }
    }
}

/// 技能缓存可驻留的 workspace 桶上限（wave-58 L3 L-1）。
///
/// 长驻桌面进程每打开一个工作区就会驻留一份技能缓存（技能多时每份数百 KB），
/// 因此分桶表必须有界：超过上限按 LRU 淘汰最久未用工作区的桶，并同步清理其逐文件缓存。
pub const MAX_SKILL_CACHE_WORKSPACES: usize = 16;

/// 技能缓存分桶表（wave-58 L3 L-1）：`canonical workspace root -> (合并技能清单, 最近使用序号)`。
///
/// LRU 写法与 [`SessionBaselineRegistry`] 一致（单调 `sequence` + `last_used` 最小者先淘汰）。
#[derive(Debug, Default)]
struct SkillCacheRegistry {
    entries: BTreeMap<PathBuf, SkillCacheEntry>,
    /// 单调递增访问序号（LRU 淘汰依据）。
    sequence: u64,
}

#[derive(Debug, Clone)]
struct SkillCacheEntry {
    skills: Vec<HotloadedSkill>,
    /// 最近一次访问（读或写）时的访问序号。
    last_used: u64,
}

impl SkillCacheRegistry {
    /// 触发一次访问并返回当前序号（饱和递增，永不 panic）。
    fn tick(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// 读取桶内容并刷新 LRU 活跃度；未命中返回 `None`。
    fn touch(&mut self, workspace: &Path) -> Option<Vec<HotloadedSkill>> {
        let now = self.tick();
        let entry = self.entries.get_mut(workspace)?;
        entry.last_used = now;
        Some(entry.skills.clone())
    }

    /// 写入（或更新）桶并做 LRU 淘汰，返回被淘汰的 workspace 列表（供调用方清理逐文件缓存）。
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    fn store(&mut self, workspace: PathBuf, skills: Vec<HotloadedSkill>) -> Vec<PathBuf> {
        let now = self.tick();
        self.entries.insert(
            workspace.clone(),
            SkillCacheEntry {
                skills,
                last_used: now,
            },
        );
        let mut evicted: Vec<PathBuf> = Vec::new();
        while self.entries.len() > MAX_SKILL_CACHE_WORKSPACES {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(candidate, _)| **candidate != workspace)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(candidate, _)| candidate.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
            evicted.push(oldest);
        }
        evicted
    }
}

/// 统一热加载与 KV-Cache 保护管理器
#[derive(Debug)]
pub struct WorkspaceHotloader {
    constitution: RwLock<Option<ConstitutionCache>>,
    /// 逐文件 Skill 缓存，键为 `{canonical_workspace_root}:{scope}:{rank}:{folder}`。
    ///
    /// Wave-58 BLOCKING-1：进程级单例跨工作区复用，键必须含 workspace 身份，且命中判定必须
    /// 比对 `fingerprint.path`（同尺寸 / 同 mtime 的不同文件不得互相冒充）。
    skill_files: RwLock<BTreeMap<String, HotloadedSkill>>,
    /// 上次扫描的合并结果，按 canonical workspace root 分桶（禁止跨工作区共享），
    /// 并受 [`MAX_SKILL_CACHE_WORKSPACES`] 有界 LRU 约束（wave-58 L3 L-1）。
    skills: RwLock<SkillCacheRegistry>,
    /// 会话基线注册表（Wave-58 F2-7：有界 LRU，容量 [`MAX_SESSION_BASELINES`]）。
    session_baselines: RwLock<SessionBaselineRegistry>,
    /// B1795705303550: 跨重启/LRU 淘汰后的会话基线与请求头快照落盘目录（`None` = 仅内存）。
    persistence_dir: Option<PathBuf>,
}

impl Default for WorkspaceHotloader {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_HOTLOADER: std::sync::OnceLock<WorkspaceHotloader> = std::sync::OnceLock::new();

/// 获取进程级全局持久化热加载管理器，确保跨轮次持有基线
pub fn get_global_workspace_hotloader() -> &'static WorkspaceHotloader {
    GLOBAL_HOTLOADER.get_or_init(WorkspaceHotloader::new)
}

/// 纯逻辑：解析用户级（全局）根目录候选，按优先级从低到高返回。
///
/// 顺序（后者优先级更高，项目级永远在其之上）：
/// 1. `~/.agents`：跨 agent 共享根（与项目级 `.agents` 约定对称）
/// 2. `~/.claude`：Claude Code 兼容根（与项目级 `.claude` 约定对称）
/// 3. `config_dir()/pony-agent`：产品自有全局根
/// 4. `$PONY_AGENT_HOME`：显式覆盖（最高）
///
/// 结果去重且保留优先级顺序；任何输入缺失只跳过该来源，不产生兜底目录。
pub fn resolve_global_agent_homes_from(
    env_home: Option<&Path>,
    config_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = home_dir {
        candidates.push(home.join(".agents"));
        candidates.push(home.join(".claude"));
    }
    if let Some(config) = config_dir {
        candidates.push(config.join("pony-agent"));
    }
    if let Some(env) = env_home {
        candidates.push(env.to_path_buf());
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut resolved: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        if candidate.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(candidate.clone()) {
            resolved.push(candidate);
        }
    }
    resolved
}

/// 解析当前进程的用户级（全局）根目录候选（读环境变量与系统目录）。
pub fn resolve_global_agent_homes() -> Vec<PathBuf> {
    let env_home = std::env::var_os(PONY_AGENT_HOME_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty());
    resolve_global_agent_homes_from(
        env_home.as_deref(),
        dirs::config_dir().as_deref(),
        dirs::home_dir().as_deref(),
    )
}

/// 解析 [`PONY_AGENT_SKILL_DIRS_ENV`] 的纯逻辑入口（不读环境，便于用例注入）。
///
/// - 空项跳过、重复项按首次出现去重，保持用户书写顺序；
/// - 不做 `~` 展开、不做存在性检查（不存在的根在枚举期自然缺席）。
pub fn resolve_custom_skill_dirs_from(raw: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in std::env::split_paths(raw) {
        if path.as_os_str().is_empty() {
            continue;
        }
        if dirs.iter().any(|existing| existing == &path) {
            continue;
        }
        dirs.push(path);
    }
    dirs
}

/// 解析自定义技能根的纯逻辑入口（合并 settings.json 的 skillDirs 与环境变量）。
///
/// 顺序语义（ISSUE-20261111-009）：
/// - `store_dirs`（来自 settings.json 的 `skillDirs` 配置项）按声明顺序排前；
/// - `env_raw`（来自环境变量 `PONY_AGENT_SKILL_DIRS`）按声明顺序兜底追加；
/// - 空项跳过、按首次出现去重，保持用户书写顺序；
/// - 不做 `~` 展开、不做存在性检查（不存在的根在枚举期自然缺席）。
pub fn resolve_custom_skill_dirs_merged(
    store_dirs: &[PathBuf],
    env_raw: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in store_dirs {
        if path.as_os_str().is_empty() {
            continue;
        }
        if dirs.iter().any(|existing| existing == path) {
            continue;
        }
        dirs.push(path.clone());
    }
    for path in resolve_custom_skill_dirs_from(env_raw) {
        if dirs.iter().any(|existing| existing == &path) {
            continue;
        }
        dirs.push(path);
    }
    dirs
}

/// 解析当前进程的自定义技能根（合并 settings.json 的 `skillDirs` 与 [`PONY_AGENT_SKILL_DIRS_ENV`]）。
pub fn resolve_custom_skill_dirs() -> Vec<PathBuf> {
    let store_dirs = crate::app_settings::AppSettingsStore::new()
        .load_view()
        .skill_dirs;
    let env_raw = std::env::var_os(PONY_AGENT_SKILL_DIRS_ENV);
    resolve_custom_skill_dirs_merged(&store_dirs, env_raw.as_deref())
}

/// 返回「当前会参与注入」的指令文件 **canonical 路径**清单（wave-58 契约 F3-4）。
///
/// 用途：会话首轮把根层已注入的来源种子化到 `TouchedInstructionMemory.seen`，
/// 使触达层（`instruction_touch`）只注入真正的子目录指令，不再重复注入根层
/// `AGENTS.md`（审查缺陷 P1-3 / 契约 F3-1）。触达层与 semistable 段必须共用本函数
/// 的结果，不得各自计算来源集合（契约第 5 节自洽性检查）。
///
/// 顺序语义：与 [`WorkspaceHotloader::resolve_constitution_with_globals`] 的层级顺序一致
/// ——全局根按 `global_homes` 顺序在前，项目祖先链（浅 → 深）在后；每级目录内按
/// [`INSTRUCTION_CANDIDATES`] 分段语义先基础候选、再 local overlay。
///
/// **空桩（Protocol 冻结，执行者实现业务逻辑）**：只做纯路径计算，不读正文、不入预算；
/// 不可读 / 不可采纳 / 越界符号链接的来源直接不出现（fail-closed）。
pub fn constitution_source_paths(workspace_root: &Path, global_homes: &[PathBuf]) -> Vec<PathBuf> {
    // 与宪法注入共用同一发现函数，保证「会注入什么」与「种子化什么」是同一来源集合，
    // 不各自计算（契约第 5 节自洽性检查）。
    let mut paths: Vec<PathBuf> = Vec::new();
    for source in discover_constitution_sources(workspace_root, global_homes) {
        // fail-closed：不可 canonicalize（悬空符号链接 / 不可读 / 无权限）的来源本就不会被
        // 注入，因此也不进入路径清单。
        let Ok(canonical) = fs::canonicalize(&source.path) else {
            continue;
        };
        // 同一物理文件经不同根到达（符号链接归一）时只记一次。
        if !paths.iter().any(|existing| existing == &canonical) {
            paths.push(canonical);
        }
    }
    paths
}

static BASELINE_PERSISTENCE_DISABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 禁用进程级 `session_baselines`（`baseline-*.json` / `header-*.json`）落盘，
/// 供 `pony --no-persist` 零会话磁盘增长路径调用。
pub fn disable_baseline_persistence() {
    BASELINE_PERSISTENCE_DISABLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn default_baseline_persistence_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        if BASELINE_PERSISTENCE_DISABLED.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        pony_protocol::sqlite_paths::data_dir_override()
            .or_else(dirs::data_local_dir)
            .map(|root| root.join("PonyAgent").join("session_baselines"))
    }
}

impl WorkspaceHotloader {
    pub fn new() -> Self {
        Self::with_persistence_dir(default_baseline_persistence_dir())
    }

    pub fn with_persistence_dir(persistence_dir: Option<PathBuf>) -> Self {
        Self {
            constitution: RwLock::new(None),
            skill_files: RwLock::new(BTreeMap::new()),
            skills: RwLock::new(SkillCacheRegistry::default()),
            session_baselines: RwLock::new(SessionBaselineRegistry::default()),
            persistence_dir,
        }
    }

    fn baseline_artifact_path(&self, key: &SessionBaselineKey, kind: &str) -> Option<PathBuf> {
        if BASELINE_PERSISTENCE_DISABLED.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let dir = self.persistence_dir.as_ref()?;
        let digest = fnv1a_hash(format!("{}\0{}\0{kind}", key.0, key.1).as_bytes());
        Some(dir.join(format!("{kind}-{digest:016x}.json")))
    }

    fn load_persisted_baseline(&self, key: &SessionBaselineKey) -> Option<SessionBaselineEntry> {
        let path = self.baseline_artifact_path(key, "baseline")?;
        let raw = fs::read_to_string(&path).ok()?;
        serde_json::from_str::<SessionBaselineEntry>(&raw).ok()
    }

    fn save_persisted_baseline(&self, key: &SessionBaselineKey, entry: &SessionBaselineEntry) {
        let Some(path) = self.baseline_artifact_path(key, "baseline") else {
            return;
        };
        if let Some(parent) = path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                eprintln!("[pony-agent][hotloader] create baseline dir failed: {err}");
                return;
            }
        }
        let Ok(payload) = serde_json::to_string(entry) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, payload).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    /// 固化或读取会话首轮请求头快照（模型/协议/工具名列表），跨重启不漂移。
    pub fn freeze_or_load_request_header<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        session_id: &str,
        current: &SessionRequestHeaderSnapshot,
    ) -> SessionRequestHeaderSnapshot {
        let root = workspace_root.as_ref();
        let key: SessionBaselineKey = (
            root.canonicalize()
                .unwrap_or_else(|_| root.to_path_buf())
                .display()
                .to_string(),
            session_id.to_string(),
        );
        let Some(path) = self.baseline_artifact_path(&key, "header") else {
            return current.clone();
        };
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(existing) = serde_json::from_str::<SessionRequestHeaderSnapshot>(&raw) {
                return existing;
            }
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(payload) = serde_json::to_string(current) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, payload).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
        current.clone()
    }

    /// 热重载/缓存命中感知：加载工作区宪法文档（遵循 AGENTS.md / CLAUDE.md 标准）
    /// 返回值：(内容, 是否命中全局文件内存缓存)
    pub fn resolve_constitution<P: AsRef<Path>>(
        &self,
        workspace_root: P,
    ) -> Option<(String, bool)> {
        let global_homes = resolve_global_agent_homes();
        self.resolve_constitution_with_globals(workspace_root, &global_homes)
    }

    /// 可注入全局根目录的宪法解析变体（测试与宿主显式装配用）。
    ///
    /// 层级顺序：全局层（按 `global_homes` 顺序）在前，项目层在最后（最高优先级）。
    /// 每层在其根目录内取首个存在的候选文件（`AGENTS.md` → `CLAUDE.md` → `.claude/CLAUDE.md`）。
    /// 仅存在单一项目层时返回原始字节，保持既有提示词形态不变。
    pub fn resolve_constitution_with_globals<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
    ) -> Option<(String, bool)> {
        self.resolve_constitution_with_budget(
            workspace_root,
            global_homes,
            InstructionBudget::default(),
        )
    }

    /// 加载（并缓存）给定来源清单的宪法层。
    /// 返回 (来源读取快照, 有界层, 是否命中内存缓存)。
    ///
    /// 缓存以「来源清单 + 单文件读取上限 + **去重前每个来源**的读取状态」为命中条件；
    /// 锁纪律：读锁内只克隆快照，stat / 读盘一律在锁外执行。
    fn load_constitution_layers(
        &self,
        sources: &[ConstitutionSource],
        max_source_bytes: usize,
    ) -> (
        Vec<ConstitutionSourceSnapshot>,
        Vec<ConstitutionLayer>,
        bool,
    ) {
        let cached_snapshot = {
            let guard = self
                .constitution
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .filter(|cached| {
                    cached.max_source_bytes == max_source_bytes
                        && cached.sources.len() == sources.len()
                        && cached
                            .sources
                            .iter()
                            .zip(sources.iter())
                            .all(|(cached, source)| {
                                cached.scope == source.scope && cached.path == source.path
                            })
                })
                .cloned()
        };

        if let Some(cached) = cached_snapshot {
            // 任一来源上次读取失败 → 强制 miss 重试（权限恢复时 mtime/size 可能不变）。
            let unchanged = cached
                .sources
                .iter()
                .all(|source| source.read_ok && source.metadata_matches());
            if unchanged {
                return (cached.sources, cached.layers, true);
            }
        }

        let snapshots: Vec<ConstitutionSourceSnapshot> = sources
            .iter()
            .map(|source| {
                ConstitutionSourceSnapshot::capture(source.scope, &source.path, max_source_bytes)
            })
            .collect();
        let layers: Vec<ConstitutionLayer> = snapshots
            .iter()
            .filter(|snapshot| snapshot.read_ok)
            .map(ConstitutionSourceSnapshot::to_layer)
            .collect();
        if layers.is_empty() {
            return (snapshots, layers, false);
        }

        let cache = ConstitutionCache {
            layers: layers.clone(),
            sources: snapshots.clone(),
            max_source_bytes,
        };
        *self
            .constitution
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cache);
        (snapshots, layers, false)
    }

    /// 热重载/缓存命中感知：多层级扫描并解析 Skills
    /// （用户级全局根 + 项目内 `.agents/skills`、`.claude/skills`）
    /// 返回值：(Skills 列表有序且稳定输出, 是否完全命中缓存未变动)
    pub fn scan_skills<P: AsRef<Path>>(&self, workspace_root: P) -> (Vec<HotloadedSkill>, bool) {
        let global_homes = resolve_global_agent_homes();
        self.scan_skills_with_globals(workspace_root, &global_homes)
    }

    /// 可注入全局根目录的 Skills 扫描变体。
    ///
    /// **签名与语义保持不变**（wave-58 F2-6）：仍返回 `(技能清单, 是否完全命中缓存未变动)`，
    /// 内部委托 `Self::scan_skills_internal`。扫描与加载共用同一信任谓词（D1），
    /// 去重键为 frontmatter `name`（D3）；被跳过的候选只体现在报告的 `omitted` 里，
    /// 不改变本方法的返回值形状。
    pub fn scan_skills_with_globals<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
    ) -> (Vec<HotloadedSkill>, bool) {
        let custom_skill_dirs = resolve_custom_skill_dirs();
        self.scan_skills_with_roots(workspace_root, global_homes, &custom_skill_dirs)
    }

    /// 可注入「全局根 + 自定义技能根」的 Skills 扫描变体（PA-173 / ISSUE-20261111-007）。
    ///
    /// 自定义根来自 [`PONY_AGENT_SKILL_DIRS_ENV`]；显式传参入口让用例不依赖进程环境，
    /// 语义与 [`Self::scan_skills_with_globals`] 完全一致。
    pub fn scan_skills_with_roots<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
        custom_skill_dirs: &[PathBuf],
    ) -> (Vec<HotloadedSkill>, bool) {
        let (report, hit) =
            self.scan_skills_internal(workspace_root.as_ref(), global_homes, custom_skill_dirs);
        (report.skills, hit)
    }

    /// 技能扫描（带省略诊断），全局根按进程环境解析（wave-58 契约 F2-6 / D2）。
    ///
    /// 语义：`skills` 只包含**可加载**的技能（扫描与加载共用同一信任谓词，见 D1），
    /// 被跳过的候选以 [`SkillOmission`] 逐条记录，供 `omitted skill:<name> (<reason>)` 标记。
    pub fn scan_skills_report<P: AsRef<Path>>(&self, workspace_root: P) -> SkillScanReport {
        let global_homes = resolve_global_agent_homes();
        self.scan_skills_report_with_globals(workspace_root, &global_homes)
    }

    /// 技能扫描（带省略诊断），可注入全局根（wave-58 契约 F2-6 / D2）。
    ///
    /// 与 [`Self::scan_skills_with_globals`] 同源（都走 `Self::scan_skills_internal`），
    /// 区别只在本方法返回被跳过候选的诊断明细。
    pub fn scan_skills_report_with_globals<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
    ) -> SkillScanReport {
        let custom_skill_dirs = resolve_custom_skill_dirs();
        self.scan_skills_report_with_roots(workspace_root, global_homes, &custom_skill_dirs)
    }

    /// 可注入「全局根 + 自定义技能根」的带诊断扫描变体（PA-173）。
    pub fn scan_skills_report_with_roots<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
        custom_skill_dirs: &[PathBuf],
    ) -> SkillScanReport {
        self.scan_skills_internal(workspace_root.as_ref(), global_homes, custom_skill_dirs)
            .0
    }

    /// 技能扫描的**唯一实现**（wave-58 F2-3 / F2-4 / F2-5 / F2-6）。
    ///
    /// 契约落点：
    /// 1. **D1 分域信任**：每个候选的 `SKILL.md` 都经
    ///    [`crate::skill_body::trust_skill_file`]（`is_trusted_skill_file` 的内部实现）判定，
    ///    与 `skill_load` 加载路径调用同一个谓词 —— 消除「清单里有、加载 404」（P1-6）。
    ///    全局根允许符号链接逃逸；项目根严格 canonical 包含，且根自身不得逃出 workspace。
    /// 2. **D2 可观测**：被跳过的候选逐条进入 `omitted`（outside_root / too_large /
    ///    duplicate_name / not_a_file），不再静默消失（P2-1 / P2-8）。
    /// 3. **D3 去重**：键 = frontmatter `name`（缺省回落目录名），同名先比 `rank`（小者胜），
    ///    同 rank 比 canonical 路径字典序（确定性，不依赖遍历顺序），败者记 `duplicate_name`。
    /// 4. **确定性**：目录项按名字排序后遍历；`omitted` 按 (name, reason, path) 排序去重。
    /// 5. **P2-3**：同一物理技能根经不同路径到达（`<ws>/.claude/skills -> .agents/skills`）
    ///    只扫描一次（canonical 根去重），避免重复 IO。
    #[expect(clippy::manual_let_else, reason = "保持既有控制流分支结构以提高错误与回退路径可读性")]
    fn scan_skills_internal(
        &self,
        workspace_root: &Path,
        global_homes: &[PathBuf],
        custom_skill_dirs: &[PathBuf],
    ) -> (SkillScanReport, bool) {
        let canonical_workspace = workspace_root.canonicalize().ok();
        // Wave-58 BLOCKING-1：workspace 身份标签（canonical 优先），用于缓存键与合并结果分桶。
        let workspace_label = canonical_workspace
            .clone()
            .unwrap_or_else(|| workspace_root.to_path_buf())
            .display()
            .to_string();
        let mut file_cache: BTreeMap<String, HotloadedSkill> = BTreeMap::new();
        let mut any_changed = false;
        let mut omitted: Vec<SkillOmission> = Vec::new();
        // (技能, canonical 的 SKILL.md 路径)：canonical 路径只用于 D3 同 rank tie-break。
        let mut candidates: Vec<(HotloadedSkill, PathBuf)> = Vec::new();

        // —— 阶段 1：技能根筛选（分域信任 + canonical 去重）——
        let scan_roots =
            collect_trusted_skill_roots(workspace_root, global_homes, custom_skill_dirs);

        // —— 阶段 2：逐候选判定 + 解析 ——
        for (scope, base_dir, rank, allow_symlink_escape, root_trusted) in scan_roots {
            let Ok(read_dir) = fs::read_dir(&base_dir) else {
                continue;
            };
            let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
            // 确定性：不依赖 read_dir 顺序。
            entries.sort_by_key(std::fs::DirEntry::file_name);

            for entry in entries {
                let path = entry.path();
                let folder_name = entry.file_name().to_string_lossy().to_string();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                // 技能候选 = 目录 / 指向目录的符号链接；普通文件条目不是技能，静默忽略。
                let is_dir_candidate = if file_type.is_dir() {
                    true
                } else if file_type.is_symlink() {
                    match fs::metadata(&path) {
                        Ok(metadata) if metadata.is_dir() => true,
                        Ok(_) => false,
                        Err(_) => {
                            // 悬空目录符号链接（P2-8）：可观测标记，不得静默消失。
                            omitted.push(SkillOmission {
                                name: folder_name,
                                reason: SkillOmissionReason::NotAFile,
                                path,
                            });
                            continue;
                        }
                    }
                } else {
                    false
                };
                if !is_dir_candidate {
                    continue;
                }
                let skill_file = path.join("SKILL.md");
                // 目录内没有 SKILL.md：不是技能目录（既有语义：静默忽略，不产生噪音）。
                if fs::symlink_metadata(&skill_file).is_err() {
                    continue;
                }

                // D1 / F2-3：扫描与加载共用的同一信任谓词。
                let trust = if root_trusted {
                    trust_skill_file(&skill_file, &base_dir, allow_symlink_escape)
                } else {
                    Err(SkillTrustRejection::OutsideRoot)
                };
                let canonical = match trust {
                    Ok(trusted) => trusted.canonical,
                    Err(rejection) => {
                        let reason = match rejection {
                            SkillTrustRejection::OutsideRoot => SkillOmissionReason::OutsideRoot,
                            SkillTrustRejection::TooLarge => SkillOmissionReason::TooLarge,
                            SkillTrustRejection::NotAFile => SkillOmissionReason::NotAFile,
                        };
                        // F2-5：超限技能仍可有界读取 frontmatter 取真实 name（D3 去重键语义一致）；
                        // 其余拒绝原因（越界 / 非文件）禁止读取目标内容，name 回落目录名。
                        let name = if reason == SkillOmissionReason::TooLarge {
                            skill_name_from_frontmatter_prefix(&skill_file).unwrap_or(folder_name)
                        } else {
                            folder_name
                        };
                        omitted.push(SkillOmission {
                            name,
                            reason,
                            path: skill_file,
                        });
                        continue;
                    }
                };

                let metadata = if let Ok(m) = fs::metadata(&skill_file) { m } else {
                    omitted.push(SkillOmission {
                        name: folder_name,
                        reason: SkillOmissionReason::NotAFile,
                        path: skill_file,
                    });
                    continue;
                };
                let mtime = metadata.modified().ok();
                let file_size = metadata.len();
                // Wave-58 BLOCKING-1：键必须含 workspace 身份 —— 进程级单例跨工作区复用，
                // 只带 `scope:rank:folder` 会让 A 工作区的同名技能冒充 B 工作区的技能。
                let cache_key = format!(
                    "{}:{}:{}:{}",
                    workspace_label,
                    scope.as_str(),
                    rank,
                    folder_name
                );

                let cached = {
                    let read_guard = self
                        .skill_files
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    read_guard.get(&cache_key).cloned()
                };

                let skill = match cached {
                    Some(existing)
                        if existing.scope == scope
                            && existing.rank == rank
                            // BLOCKING-1：同尺寸 + 同 mtime 的不同文件不得互相冒充。
                            && existing.fingerprint.path == skill_file
                            && existing.path == skill_file
                            // 修复 B071: 增加 mtime 比对的容差（±1s），防止文件系统精度抖动导致缓存失效
                            && existing.fingerprint.mtime.is_some_and(|t| mtime.is_some_and(|mt| t.duration_since(mt).map(|d| d.as_secs() < 1).unwrap_or(false) || mt.duration_since(t).map(|d| d.as_secs() < 1).unwrap_or(false)))
                            && existing.fingerprint.file_size == file_size =>
                    {
                        existing
                    }
                    _ => {
                        any_changed = true;
                        // B7：只为解析 frontmatter 读取有界前缀。
                        if let Some((fingerprint, content)) = FileFingerprint::compute_bounded(
                            &skill_file,
                            SKILL_FRONTMATTER_READ_LIMIT,
                        ) {
                            let (
                                parsed_name,
                                description,
                                user_invocable,
                                allowed_tools,
                                disable_model_invocation,
                                model_invocable,
                            ) = parse_skill_metadata(&content, &folder_name);
                            HotloadedSkill {
                                name: parsed_name,
                                description,
                                user_invocable,
                                allowed_tools,
                                path: skill_file.clone(),
                                fingerprint,
                                scope,
                                rank,
                                disable_model_invocation,
                                model_invocable,
                            }
                        } else {
                            omitted.push(SkillOmission {
                                name: folder_name,
                                reason: SkillOmissionReason::NotAFile,
                                path: skill_file,
                            });
                            continue;
                        }
                    }
                };

                file_cache.insert(cache_key, skill.clone());
                candidates.push((skill, canonical));
            }
        }

        // —— 阶段 3：D3 去重（键 = frontmatter name，缺省目录名）——
        let report = dedupe_skill_candidates(candidates, omitted);
        let change_state = if any_changed {
            SkillScanChangeState::Changed
        } else {
            SkillScanChangeState::Unchanged
        };
        self.commit_skill_scan_cache(
            canonical_workspace,
            workspace_root,
            &workspace_label,
            change_state,
            file_cache,
            report,
        )
    }

    fn commit_skill_scan_cache(
        &self,
        canonical_workspace: Option<PathBuf>,
        workspace_root: &Path,
        workspace_label: &str,
        change_state: SkillScanChangeState,
        file_cache: BTreeMap<String, HotloadedSkill>,
        report: SkillScanReport,
    ) -> (SkillScanReport, bool) {
        // 合并结果按 canonical workspace root 分桶（BLOCKING-1：单例不得跨工作区共享）。
        let workspace_bucket = canonical_workspace.unwrap_or_else(|| workspace_root.to_path_buf());
        {
            let mut guard = self
                .skills
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if change_state == SkillScanChangeState::Unchanged
                && guard.touch(&workspace_bucket).as_ref() == Some(&report.skills)
            {
                return (report, true);
            }
        }

        // 写入分桶表并做 LRU 淘汰（wave-58 L3 L-1）：被淘汰工作区等同「首次访问」。
        let evicted_workspaces = self
            .skills
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .store(workspace_bucket, report.skills.clone());

        {
            let mut guard = self
                .skill_files
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 只替换本工作区的缓存切片，其他工作区的条目保持不变。
            let prefix = format!("{workspace_label}:");
            guard.retain(|key, _| !key.starts_with(&prefix));
            // 被淘汰工作区的逐文件缓存同步清除，避免内存泄漏。
            for evicted in &evicted_workspaces {
                let evicted_prefix = format!("{}:", evicted.display());
                guard.retain(|key, _| !key.starts_with(&evicted_prefix));
                eprintln!(
                    "[pony-agent][hotloader] skill cache evicted: workspace={} reason=lru_capacity cap={MAX_SKILL_CACHE_WORKSPACES}",
                    evicted.display()
                );
            }
            for (key, value) in file_cache {
                guard.insert(key, value);
            }
        }
        (report, false)
    }

    /// 会话 KV-Cache 保护机制（Append-Only Delta Update）：
    /// 1. 若会话为首次轮次（turn_count <= 1 或无基线）：将当前宪法与 Skills 固化为该会话的永久静态前缀基线；
    /// 2. 若会话已有基线且文件发生变动：**绝对不篡改头部静态基线**（防止全量历史 KV Cache 失效），而是计算出增量 Delta，生成一条追加在队尾的 Notice 提示。
    pub fn resolve_session_prompt_context<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        workspace_root: P,
    ) -> (String, Option<String>) {
        let global_homes = resolve_global_agent_homes();
        self.resolve_session_prompt_context_with_globals(
            session_id,
            turn_count,
            workspace_root,
            &global_homes,
        )
    }

    /// 可注入全局根目录的会话前缀变体（测试与宿主显式装配用）。
    pub fn resolve_session_prompt_context_with_globals<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        workspace_root: P,
        global_homes: &[PathBuf],
    ) -> (String, Option<String>) {
        self.resolve_session_prompt_context_with_budget(
            session_id,
            turn_count,
            workspace_root,
            global_homes,
            InstructionBudget::default(),
        )
    }

    /// 可显式指定注入预算的会话前缀变体。
    ///
    /// 静态前缀一旦固化即永不重写（KV-Cache 头保护）；预算变化与宪法/技能变化一样，
    /// 只以 Append-Only notice 表达。
    pub fn resolve_session_prompt_context_with_budget<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
    ) -> (String, Option<String>) {
        self.resolve_session_prompt_context_with_budget_and_catalog(
            session_id,
            turn_count,
            workspace_root,
            global_homes,
            budget,
            SkillCatalogBudget::unlimited(),
        )
    }

    /// 会话前缀变体：技能清单同时受 [`SkillCatalogBudget`] 约束（wave-58 D5'）。
    ///
    /// 供 `context.rs` 按 provider 上下文窗口计算清单预算后调用；`catalog_budget` 为
    /// [`SkillCatalogBudget::unlimited`] 时与既有 [`Self::resolve_session_prompt_context_with_budget`]
    /// 字节完全一致。超预算条目从尾部丢弃并输出 `omitted skill:<name> (budget)` 标记。
    ///
    /// 注意：为保证首轮固化的前缀可复现，调用方应传入**会话内稳定**的预算
    /// （同一 provider 窗口）；中途变化只影响下一次渲染，不会被记为宪法/技能变更。
    pub fn resolve_session_prompt_context_with_budget_and_catalog<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
        catalog_budget: SkillCatalogBudget,
    ) -> (String, Option<String>) {
        self.resolve_session_prompt_context_with_budget_and_catalog_for_primitives(
            session_id,
            turn_count,
            workspace_root,
            global_homes,
            budget,
            catalog_budget,
            None,
        )
    }

    /// Wave 3：按实例活跃 primitive 集合裁剪技能目录段（`skill_load` 未装配时跳过目录头，不留悬空标题）。
    #[expect(clippy::too_many_arguments, reason = "mirrors legacy budget/catalog signature while adding active primitive filter")]
    pub fn resolve_session_prompt_context_with_budget_and_catalog_for_primitives<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
        catalog_budget: SkillCatalogBudget,
        active_primitives: Option<&std::collections::BTreeSet<String>>,
    ) -> (String, Option<String>) {
        self.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
            session_id,
            turn_count,
            None,
            workspace_root,
            global_homes,
            budget,
            catalog_budget,
            active_primitives,
        )
    }

    fn lookup_reusable_session_baseline(
        &self,
        baseline_key: &SessionBaselineKey,
        turn_count: usize,
        compaction_tag: Option<&str>,
    ) -> (Option<SessionBaselineEntry>, bool) {
        let in_memory = {
            let mut baselines = self
                .session_baselines
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            baselines.touch_entry(baseline_key)
        };
        let existing = match in_memory {
            Some(entry) => Some(entry),
            None => self.load_persisted_baseline(baseline_key).inspect(|loaded| {
                let mut baselines = self
                    .session_baselines
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                baselines.insert_entry(
                    baseline_key.clone(),
                    loaded.snapshot.clone(),
                    loaded.catalog_budget,
                    loaded.omitted.clone(),
                    loaded.prefix.clone(),
                    loaded.last_compacted_trace_turn_id.clone(),
                    loaded.last_seen_turn_count,
                );
            }),
        };
        let Some(entry) = existing else {
            return (None, false);
        };
        let epoch_matches = entry.last_compacted_trace_turn_id.as_deref() == compaction_tag;
        let not_rewound = entry.last_seen_turn_count.is_none_or(|prev| turn_count >= prev);
        if epoch_matches && not_rewound {
            let mut baselines = self
                .session_baselines
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            baselines.record_turn_count(baseline_key, turn_count);
            (Some(entry), false)
        } else {
            (None, true)
        }
    }

    /// L3-8：与 `session_prefix_freeze` 对齐的纪元感知会话基线解析（支持 turn 0→1 延续、压缩纪元刷新、rewind 刷新与空白 session_id 旁路）。
    #[expect(clippy::too_many_arguments, reason = "epoch-aware extension of budget/catalog/primitive resolver")]
    pub fn resolve_session_prompt_context_with_budget_and_catalog_for_epoch<P: AsRef<Path>>(
        &self,
        session_id: &str,
        turn_count: usize,
        last_compacted_trace_turn_id: Option<&str>,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
        catalog_budget: SkillCatalogBudget,
        active_primitives: Option<&std::collections::BTreeSet<String>>,
    ) -> (String, Option<String>) {
        let catalog_budget = if active_primitives.is_some_and(|set| !set.contains("skill_load")) {
            SkillCatalogBudget {
                max_bytes: 0,
                max_entries: 0,
            }
        } else {
            catalog_budget
        };
        let workspace_root = workspace_root.as_ref();
        let (current_constitution, _) = self
            .resolve_constitution_with_budget(workspace_root, global_homes, budget)
            .unwrap_or_else(|| (String::new(), true));
        let (report, _) =
            self.scan_skills_internal(workspace_root, global_homes, &resolve_custom_skill_dirs());
        let current_skills = apply_skill_injection_budget(report.skills, budget);
        let trimmed_session_id = session_id.trim();
        if trimmed_session_id.is_empty() {
            let static_prefix = self.render_prompt_prefix_with_budget_for_primitives(
                Some(&current_constitution),
                &current_skills,
                catalog_budget,
                &report.omitted,
                active_primitives,
            );
            return (static_prefix, None);
        }

        let const_hash = fnv1a_hash(current_constitution.as_bytes());
        let skills_hash = skill_set_hash(&current_skills);
        let compaction_tag = last_compacted_trace_turn_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let baseline_key: SessionBaselineKey = (
            workspace_root
                .canonicalize()
                .unwrap_or_else(|_| workspace_root.to_path_buf())
                .display()
                .to_string(),
            trimmed_session_id.to_string(),
        );

        let (replayed, intentional_refresh) = self.lookup_reusable_session_baseline(
            &baseline_key,
            turn_count,
            compaction_tag.as_deref(),
        );

        if let Some(entry) = replayed {
            let baseline = entry.snapshot;
            let skill_load_disabled =
                active_primitives.is_some_and(|set| !set.contains("skill_load"));
            let const_changed = baseline.constitution_hash != const_hash;
            let skills_changed = !skill_load_disabled && baseline.skills_hash != skills_hash;
            let budget_changed = baseline.budget != budget;
            let catalog_changed = entry.catalog_budget != catalog_budget;
            let replay_prefix = if catalog_changed {
                self.render_prompt_prefix_with_budget_for_primitives(
                    Some(&baseline.constitution_content),
                    &baseline.skills,
                    catalog_budget,
                    &entry.omitted,
                    active_primitives,
                )
            } else {
                entry.prefix
            };
            if !const_changed && !skills_changed && !budget_changed && !catalog_changed {
                return (replay_prefix, None);
            }
            let visible_skills = if skill_load_disabled {
                Vec::new()
            } else {
                current_skills
                    .iter()
                    .filter(|s| s.model_invocable)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let delta_notice = build_session_delta_notice(
                &baseline,
                &visible_skills,
                const_changed,
                skills_changed,
                budget_changed,
                catalog_changed,
            );
            return (replay_prefix, delta_notice);
        }

        let static_prefix = self.render_prompt_prefix_with_budget_for_primitives(
            Some(&current_constitution),
            &current_skills,
            catalog_budget,
            &report.omitted,
            active_primitives,
        );
        if turn_count > 1 && !intentional_refresh {
            eprintln!(
                "[pony-agent][hotloader] session baseline missing: session={trimmed_session_id} turn={turn_count} reason=not_retained (lru_capacity={MAX_SESSION_BASELINES} or process restart); prefix re-baselined"
            );
        }

        let baseline = SessionBaselineSnapshot {
            constitution_hash: const_hash,
            constitution_content: current_constitution,
            skills_hash,
            skills: current_skills,
            budget,
        };
        let persisted_entry = SessionBaselineEntry {
            snapshot: baseline.clone(),
            catalog_budget,
            omitted: report.omitted.clone(),
            prefix: static_prefix.clone(),
            last_used: 0,
            last_compacted_trace_turn_id: compaction_tag.clone(),
            last_seen_turn_count: Some(turn_count),
        };
        {
            let mut baselines = self
                .session_baselines
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            baselines.insert_entry(
                baseline_key.clone(),
                baseline,
                catalog_budget,
                report.omitted,
                static_prefix.clone(),
                compaction_tag,
                Some(turn_count),
            );
        }
        self.save_persisted_baseline(&baseline_key, &persisted_entry);
        (static_prefix, None)
    }

    /// 构造静态保真的 Prompt 前缀块，确保 Prompt Cache 最佳命中。
    ///
    /// **既有语义不变**（wave-58 D5'）：不裁剪技能清单；需要按窗口预算裁剪请调用
    /// [`Self::build_cached_prompt_prefix_with_budget`]。
    pub fn build_cached_prompt_prefix(
        &self,
        constitution_content: Option<&str>,
        skills: &[HotloadedSkill],
    ) -> String {
        self.build_cached_prompt_prefix_with_budget(
            constitution_content,
            skills,
            SkillCatalogBudget::unlimited(),
        )
    }

    /// 构造静态 Prompt 前缀块，技能清单受 [`SkillCatalogBudget`] 约束（wave-58 D5'）。
    ///
    /// 裁剪语义：
    /// - 裁剪前先按 `(rank 升序, 项目层优先, name 字典序)` 定优先级，**从低优先级**丢弃；
    /// - 被丢弃的条目最多输出 8 条 `omitted skill:<name> (budget)` 标记，其余折叠为
    ///   一行 `omitted skills: N more (catalog budget)`；
    /// - 保留条目仍按传入顺序渲染（前缀不因裁剪改变顺序）；
    /// - 宪法段不受目录预算影响（照旧完整渲染）；
    /// - 预算连标题都放不下时整段清单不渲染（fail-safe，不输出半截标题）。
    pub fn build_cached_prompt_prefix_with_budget(
        &self,
        constitution_content: Option<&str>,
        skills: &[HotloadedSkill],
        catalog_budget: SkillCatalogBudget,
    ) -> String {
        self.render_prompt_prefix_with_budget(constitution_content, skills, catalog_budget, &[])
    }

    /// 构造静态 Prompt 前缀块，技能清单受 [`SkillCatalogBudget`] 约束，并透传外部 omitted 标记。
    pub fn build_cached_prompt_prefix_with_omissions(
        &self,
        constitution_content: Option<&str>,
        skills: &[HotloadedSkill],
        catalog_budget: SkillCatalogBudget,
        omitted: &[SkillOmission],
    ) -> String {
        self.render_prompt_prefix_with_budget(constitution_content, skills, catalog_budget, omitted)
    }

    /// 前缀渲染的唯一实现（wave-58 D5' + D2 / L3-B4）：技能清单预算裁剪 + omitted 标记。
    ///
    /// `omitted` 为扫描阶段被跳过的候选（[`SkillOmission`]），其标记与预算裁剪标记共用
    /// ≤8 条具名上限与折叠行，一并计入清单段预算。
    fn render_prompt_prefix_with_budget(
        &self,
        constitution_content: Option<&str>,
        skills: &[HotloadedSkill],
        catalog_budget: SkillCatalogBudget,
        omitted: &[SkillOmission],
    ) -> String {
        self.render_prompt_prefix_with_budget_for_primitives(
            constitution_content,
            skills,
            catalog_budget,
            omitted,
            None,
        )
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    fn render_prompt_prefix_with_budget_for_primitives(
        &self,
        constitution_content: Option<&str>,
        skills: &[HotloadedSkill],
        catalog_budget: SkillCatalogBudget,
        omitted: &[SkillOmission],
        active_primitives: Option<&std::collections::BTreeSet<String>>,
    ) -> String {
        let mut prefix = String::with_capacity(4096);

        if let Some(const_text) = constitution_content {
            if !const_text.trim().is_empty() {
                prefix.push_str("=== WORKSPACE CONSTITUTION & RULES ===\n");
                prefix.push_str(const_text.trim());
                prefix.push_str("\n\n");
            }
        }

        // 分离 model_invocable 与不可供模型调用的技能（PLAN-20261111-02 Step 2）
        let mut model_skills: Vec<HotloadedSkill> = Vec::new();
        let mut effective_omitted: Vec<SkillOmission> = omitted.to_vec();
        for skill in skills {
            if skill.model_invocable {
                model_skills.push(skill.clone());
            } else {
                effective_omitted.push(SkillOmission {
                    name: skill.name.clone(),
                    reason: SkillOmissionReason::ModelInvocationDisabled,
                    path: skill.path.clone(),
                });
            }
        }

        if !model_skills.is_empty() || !effective_omitted.is_empty() {
            // D1（设计稿 v3）：三条强制语义在 BASE_PROMPT（`system_prompt_template.rs`，
            // 小窗口/目录整段跳过时仍在），目录 header 只留一句短指引。
            // B138 单一真源：工具名走 `{{tool:skill_load}}` 槽位，由工具注册表渲染，
            // 模板本体不出现工具专名（与 BASE_PROMPT 同一渲染器）。
            const CATALOG_HEADER_TEMPLATE: &str = concat!(
                "=== AVAILABLE REUSABLE SKILLS ===\n",
                "清单只列名字与摘要；本轮要用某技能，先调用 `{{tool:skill_load}}` 取正文，不得凭摘要执行。\n",
            );
            let header = match active_primitives {
                Some(active) => {
                    let Some(rendered_header) =
                        crate::tools::prompt_contract::render_system_prompt_for(
                            CATALOG_HEADER_TEMPLATE,
                            active,
                        )
                    else {
                        return prefix;
                    };
                    rendered_header
                }
                None => crate::tools::prompt_contract::render_system_prompt(CATALOG_HEADER_TEMPLATE),
            };
            let header_bytes = header.len();
            if catalog_budget.max_bytes < header_bytes {
                // 预算连标题都放不下：整段不渲染（宪法照旧），不输出半截清单。
                return prefix;
            }
            // wave-58 F2-1 / F1-2：块标量描述可能含换行，清单必须保持「每个技能一行」，
            // 因此渲染时把描述内的换行压平为空格（`HotloadedSkill.description` 本身保持原文）。
            let lines: Vec<String> = model_skills
                .iter()
                .map(|skill| {
                    // wave-58 L3-B F-1：name / description 均为不可信文本，进入模型可见清单前转义
                    // （换行与控制字符压平、反引号与连续等号剔除），并各自受限长。
                    format!(
                        "- `{}` [{}]: {}\n",
                        manifest_display_name(skill),
                        skill.scope.as_str(),
                        manifest_description(skill)
                    )
                })
                .collect();
            let short_lines: Vec<String> = model_skills
                .iter()
                .map(|skill| {
                    format!(
                        "- `{}` [{}]: (description truncated, load with skill_load)\n",
                        manifest_display_name(skill),
                        skill.scope.as_str()
                    )
                })
                .collect();

            // 1) 裁剪优先级（与 `scan_skills_with_budget` 的 `by_priority` 同口径）：
            //    rank 小者优先 → 同 rank 项目层优先 → name 字典序 → 原返回顺序（确定性）。
            //    注意：`scan_skills_internal` 的返回顺序是 name 字典序，**不是**优先级顺序，
            //    因此绝不能用「从尾部丢弃」代替优先级裁剪，否则字典序靠后的项目技能会被
            //    全局技能挤掉（wave-58 F1-6 大窗口分支）。
            let mut priority: Vec<usize> = (0..model_skills.len()).collect();
            priority.sort_by(|&left, &right| {
                model_skills[left]
                    .rank
                    .cmp(&model_skills[right].rank)
                    .then(model_skills[right].scope.cmp(&model_skills[left].scope))
                    .then(model_skills[left].name.cmp(&model_skills[right].name))
                    .then(left.cmp(&right))
            });

            // 2) 两级保留选取（字节预算 + 条目上限，PLAN-20261111-02 Step 4）：
            //    - 先为条目分配最短行保真底座（只要预算允许，全部技能名均在目录中可见，消除「可载而不知」）
            //    - 再用剩余预算按优先级将最短行升级为完整描述行（受 max_entries 与字节上限约束）
            let max_markers_budget = 1024;
            let available_bytes = catalog_budget
                .max_bytes
                .saturating_sub(header_bytes + max_markers_budget);

            let mut full_flags = vec![false; model_skills.len()];
            let mut short_flags = vec![false; model_skills.len()];
            let mut short_cost = 0usize;

            for &index in &priority {
                let s_len = short_lines[index].len();
                if short_cost + s_len <= available_bytes {
                    short_flags[index] = true;
                    short_cost += s_len;
                }
            }

            let mut used = header_bytes + short_cost;
            let mut full_count = 0usize;
            for &index in &priority {
                if !short_flags[index] || full_count >= catalog_budget.max_entries {
                    continue;
                }
                let upgrade_delta = lines[index].len().saturating_sub(short_lines[index].len());
                if used + upgrade_delta + max_markers_budget <= catalog_budget.max_bytes {
                    used += upgrade_delta;
                    full_flags[index] = true;
                    short_flags[index] = false;
                    full_count += 1;
                }
            }

            // 3) 标记行同样吃预算：放不下时按优先级从低到高继续收缩保留集合（有界收敛）。
            loop {
                // 「被丢弃」= 既没有完整行、也没有最短行（两级渲染都不成立）。
                // 只按 `full_flags` 判定会把**已渲染短行**的技能同时计入
                // `omitted skill:<name> (budget)` 诊断行，导致目录自相矛盾
                // （同一技能既可见又被报告为预算丢弃）。
                let dropped: Vec<usize> = priority
                    .iter()
                    .copied()
                    .filter(|&index| !full_flags[index] && !short_flags[index])
                    .collect();
                let markers = catalog_marker_lines(&effective_omitted, &model_skills, &dropped);
                let markers_bytes: usize = markers.iter().map(String::len).sum();
                if used + markers_bytes <= catalog_budget.max_bytes {
                    // 4) 渲染：保留集合按**原返回顺序**输出（全行或最短行，前缀稳定），
                    //    标记按被丢弃者的同一优先级顺序输出。
                    prefix.push_str(&header);
                    for index in 0..model_skills.len() {
                        if full_flags[index] {
                            prefix.push_str(&lines[index]);
                        } else if short_flags[index] {
                            prefix.push_str(&short_lines[index]);
                        }
                    }
                    for marker in &markers {
                        prefix.push_str(marker);
                    }
                    prefix.push('\n');
                    return prefix;
                }
                // 超限收缩：先收缩 short_line，再将 full_line 降级为 short_line
                if let Some(weakest_short) = priority.iter().rev().copied().find(|&index| short_flags[index]) {
                    short_flags[weakest_short] = false;
                    used -= short_lines[weakest_short].len();
                } else if let Some(weakest_full) = priority.iter().rev().copied().find(|&index| full_flags[index]) {
                    full_flags[weakest_full] = false;
                    let downgrade_delta = lines[weakest_full].len().saturating_sub(short_lines[weakest_full].len());
                    used -= downgrade_delta;
                    short_flags[weakest_full] = true;
                } else {
                    // 已无条目可丢：仍要尽量输出扫描 omitted 标记（预算允许时）。
                    let fallback = catalog_marker_lines(&effective_omitted, &model_skills, &[]);
                    let fallback_bytes: usize = fallback.iter().map(String::len).sum();
                    if header_bytes + fallback_bytes <= catalog_budget.max_bytes {
                        prefix.push_str(&header);
                        for marker in &fallback {
                            prefix.push_str(marker);
                        }
                        prefix.push('\n');
                    }
                    return prefix;
                }
            }
        }

        prefix
    }
}

/// 技能清单预算（wave-58 D5'）：字节上限 + 条目上限。
///
/// `unlimited()` 表示不裁剪（既有 [`WorkspaceHotloader::build_cached_prompt_prefix`] 语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCatalogBudget {
    /// 技能清单段允许占用的最大字节数（含标题与 `omitted` 标记行）。
    pub max_bytes: usize,
    /// 最多列出的技能条数。
    pub max_entries: usize,
}

impl SkillCatalogBudget {
    /// 不裁剪（既有行为）。
    pub const fn unlimited() -> Self {
        Self {
            max_bytes: usize::MAX,
            max_entries: usize::MAX,
        }
    }

    /// 显式预算：字节上限 + 条目上限。
    pub const fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
        }
    }
}

impl Default for SkillCatalogBudget {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// 清单 token 转义（wave-58 L3-B F-1，安全）：技能名 / 描述 / `omitted` 标记都是模型可见
/// 文本，必须防止恶意技能伪造条目行、伪造诊断行甚至伪造 `=== ... ===` 段落标题。
///
/// 规则（最小实现）：
/// 1. 换行 / 回车 / 制表 / 其他控制字符压成单空格；
/// 2. 连续空白折叠为一（`flatten_single_line` 已含该语义，这里统一复用）；
/// 3. 删除 `` ` ``（避免提前闭合 `- `name`` 的行格式）；
/// 4. 删除长度 ≥3 的连续等号串（避免伪造段落标题）。
pub fn sanitize_manifest_token(raw: &str) -> String {
    let flattened = flatten_single_line(raw);
    let mut cleaned = String::with_capacity(flattened.len());
    let mut equal_run = 0usize;
    for character in flattened.chars() {
        if character == '`' {
            continue;
        }
        if character == '=' {
            equal_run += 1;
            if equal_run >= 3 {
                // 三个及以上连续等号：整段丢弃（前面已写入的 1..2 个也回退掉）。
                while cleaned.ends_with('=') {
                    cleaned.pop();
                }
                continue;
            }
        } else {
            equal_run = 0;
        }
        cleaned.push(character);
    }
    cleaned.trim().to_string()
}

/// 清单显示名（wave-58 L3-B F-1）：sanitize 后为空则回落目录名，再为空才用占位名。
fn manifest_display_name(skill: &HotloadedSkill) -> String {
    let sanitized = sanitize_manifest_token(&skill.name);
    if !sanitized.is_empty() {
        return truncate_description(&sanitized, MAX_SKILL_NAME_CHARS);
    }
    let folder = skill
        .path
        .parent()
        .and_then(|directory| directory.file_name())
        .and_then(|folder| folder.to_str())
        .unwrap_or_default();
    let fallback = sanitize_manifest_token(folder);
    if fallback.is_empty() {
        "unnamed-skill".to_string()
    } else {
        truncate_description(&fallback, MAX_SKILL_NAME_CHARS)
    }
}

/// 清单里技能描述的字符上限（收敛至 500 字符，对齐 dsh catalogDescriptionMaxLength=500，PLAN-20261111-02 Step 4）。
pub const MAX_SKILL_CATALOG_DESCRIPTION_CHARS: usize = 500;

/// 清单描述（wave-58 L3-B F-1）：先 sanitize 再按 500 字符截断。
fn manifest_description(skill: &HotloadedSkill) -> String {
    truncate_description(
        &sanitize_manifest_token(&skill.description),
        MAX_SKILL_CATALOG_DESCRIPTION_CHARS,
    )
}

/// 清单里技能名的字符上限（wave-58 L3-B F-1）。
const MAX_SKILL_NAME_CHARS: usize = 64;

/// 清单裁剪标记（wave-58 D5'）：最多 [`MAX_SKILL_CATALOG_OMISSION_MARKERS`] 条具名标记，
/// 其余折叠为一行计数标记。
pub const MAX_SKILL_CATALOG_OMISSION_MARKERS: usize = 8;

/// 生成清单尾部标记行（wave-58 D5' + D2 / L3-B4）。
///
/// 顺序与格式：
/// 1. 扫描阶段被跳过的候选：`omitted skill:<name> (<reason>)`（D2 契约格式，`omitted` 顺序）；
/// 2. 预算裁剪丢弃的条目：`omitted skill:<name> (budget)`（按 `dropped` 优先级顺序）；
/// 3. 具名标记合计 ≤ [`MAX_SKILL_CATALOG_OMISSION_MARKERS`] 条，其余折叠为
///    `omitted skills: N more (catalog budget)`。
fn catalog_marker_lines(
    omitted: &[SkillOmission],
    skills: &[HotloadedSkill],
    dropped: &[usize],
) -> Vec<String> {
    let mut named: Vec<String> = omitted.iter().map(SkillOmission::marker).collect();
    named.extend(
        dropped
            .iter()
            .filter_map(|&index| skills.get(index))
            .map(|skill| format!("omitted skill:{} (budget)", skill.name)),
    );
    if named.is_empty() {
        return Vec::new();
    }
    let total = named.len();
    let mut lines: Vec<String> = named
        .into_iter()
        .take(MAX_SKILL_CATALOG_OMISSION_MARKERS)
        .map(|marker| format!("{marker}\n"))
        .collect();
    let remaining = total.saturating_sub(MAX_SKILL_CATALOG_OMISSION_MARKERS);
    if remaining > 0 {
        lines.push(format!(
            "omitted skills: {remaining} more (catalog budget)\n"
        ));
    }
    lines
}

/// 技能集合指纹（会话基线变更检测用）：name + scope + description + 内容哈希。
fn skill_set_hash(skills: &[HotloadedSkill]) -> u64 {
    let mut hash_input = Vec::new();
    for skill in skills {
        hash_input.extend_from_slice(skill.name.as_bytes());
        hash_input.extend_from_slice(skill.scope.as_str().as_bytes());
        hash_input.extend_from_slice(skill.description.as_bytes());
        hash_input.extend_from_slice(&skill.fingerprint.content_hash.to_le_bytes());
    }
    fnv1a_hash(&hash_input)
}

/// 按 [`InstructionBudget`] 丢弃超出注入预算的技能（既有 wave-42 语义，抽出供多处复用）。
///
/// 超限时从**最低优先级**开始丢弃：rank 大者先出局，同 rank 全局层先出局。
fn apply_skill_injection_budget(
    skills: Vec<HotloadedSkill>,
    budget: InstructionBudget,
) -> Vec<HotloadedSkill> {
    let costs: Vec<usize> = skills.iter().map(skill_injection_cost).collect();
    let mut total: usize = costs.iter().sum();
    if total <= budget.max_bytes {
        return skills;
    }

    // 优先级从高到低：rank 小者优先；同 rank 时项目层优先；再按既定列表顺序。
    let mut by_priority: Vec<usize> = (0..skills.len()).collect();
    by_priority.sort_by(|&left, &right| {
        skills[left]
            .rank
            .cmp(&skills[right].rank)
            .then(skills[right].scope.cmp(&skills[left].scope))
            .then(left.cmp(&right))
    });

    let mut dropped: HashSet<usize> = HashSet::new();
    for index in by_priority.into_iter().rev() {
        if total <= budget.max_bytes {
            break;
        }
        total -= costs[index];
        dropped.insert(index);
    }

    skills
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, skill)| skill)
        .collect()
}

/// 会话中途变更 notice 的唯一拼装实现（wave-42 Append-Only 语义，逐字保持既有文案）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn build_session_delta_notice(
    baseline: &SessionBaselineSnapshot,
    current_skills: &[HotloadedSkill],
    const_changed: bool,
    skills_changed: bool,
    budget_changed: bool,
    catalog_changed: bool,
) -> Option<String> {
    let mut lines = Vec::new();
    if const_changed {
        lines.push("- Workspace constitution/rules updated. Latest guidelines are active.".to_string());
    }
    if budget_changed {
        lines.push("- Instruction injection budget changed. Baseline prefix is retained.".to_string());
    }
    if catalog_changed {
        lines.push(
            "- Skill catalog budget changed. Catalog re-rendered from the session baseline to fit the current context window.".to_string(),
        );
    }
    if skills_changed {
        let old_names: Vec<_> = baseline
            .skills
            .iter()
            .filter(|s| s.model_invocable)
            .map(|s| &s.name)
            .collect();
        let new_names: Vec<_> = current_skills
            .iter()
            .filter(|s| s.model_invocable)
            .map(|s| &s.name)
            .collect();
        let added: Vec<_> = new_names
            .iter()
            .filter(|n| !old_names.contains(n))
            .collect();
        let removed: Vec<_> = old_names
            .iter()
            .filter(|n| !new_names.contains(n))
            .collect();
        if !added.is_empty() {
            lines.push(format!("- Newly installed skills: {added:?}"));
        }
        if !removed.is_empty() {
            lines.push(format!("- Removed skills: {removed:?}"));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "Notice: Workspace configuration was updated mid-session:\n{}\n",
        lines.join("\n")
    ))
}

/// 宪法来源候选：作用域 + 被采纳的文件 + 其作用域根（canonical 包含校验基准）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConstitutionSource {
    scope: AgentScope,
    path: PathBuf,
    root: PathBuf,
}

/// 采纳判定（fail-closed）：只有「链接本身不是目录/FIFO/设备/套接字」且「canonical 后
/// 是普通文件」且「落在作用域根内」的候选才可被读取。
///
/// 先用 `symlink_metadata` 判型，避免对 FIFO/设备文件发起读取而阻塞或注入非文件内容；
/// 符号链接一律解析后再校验归属，`ln -s /tmp/out/secret ws/AGENTS.md` 这类逃逸被拒绝。
fn is_adoptable_constitution_file(path: &Path, root: &Path) -> bool {
    let Ok(link_metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    let file_type = link_metadata.file_type();
    if file_type.is_dir() || (!file_type.is_file() && !file_type.is_symlink()) {
        return false;
    }

    let (Ok(canonical), Ok(canonical_root)) = (fs::canonicalize(path), fs::canonicalize(root))
    else {
        return false;
    };
    if !canonical.starts_with(&canonical_root) {
        return false;
    }
    match fs::metadata(&canonical) {
        Ok(metadata) => metadata.is_file(),
        Err(_) => false,
    }
}

/// 在根目录内按候选顺序取首个**可采纳**文件。
fn first_existing_constitution(root: &Path) -> Option<PathBuf> {
    for candidate in CONSTITUTION_CANDIDATES {
        let path = root.join(candidate);
        if is_adoptable_constitution_file(&path, root) {
            return Some(path);
        }
    }
    None
}

/// 探测单个目录内的 local overlay（个人覆盖层）：按候选顺序取首个可采纳文件。
fn first_existing_local_overlay(root: &Path) -> Option<PathBuf> {
    for candidate in LOCAL_OVERLAY_CANDIDATES {
        let path = root.join(candidate);
        if is_adoptable_constitution_file(&path, root) {
            return Some(path);
        }
    }
    None
}

/// 汇总宪法来源：全局根按顺序在前，祖先链（root→cwd，浅→深）在后（最高优先级）。
///
/// 每级链目录先取基础候选首命中，再取 local overlay 首命中（overlay 排在 base 之后，
/// 即在同一目录内具有更高优先级）。
fn discover_constitution_sources(
    workspace_root: &Path,
    global_homes: &[PathBuf],
) -> Vec<ConstitutionSource> {
    let mut sources: Vec<ConstitutionSource> = Vec::new();
    for home in global_homes {
        if let Some(path) = first_existing_constitution(home) {
            sources.push(ConstitutionSource {
                scope: AgentScope::Global,
                path,
                root: home.clone(),
            });
        }
    }
    // 宪法发现不做无界上探：bound 未由调用方给出前 root=cwd=workspace_root，避免载入宿主 home 层指令。
    let chain = ancestor_chain(workspace_root, workspace_root);
    for dir in chain {
        if let Some(path) = first_existing_constitution(&dir) {
            sources.push(ConstitutionSource {
                scope: AgentScope::Project,
                path,
                root: dir.clone(),
            });
        }
        if let Some(path) = first_existing_local_overlay(&dir) {
            sources.push(ConstitutionSource {
                scope: AgentScope::Project,
                path,
                root: dir.clone(),
            });
        }
    }
    sources
}

/// 单个技能根的解析结果——**扫描与加载共用的单一枚举**（PA-173 / ISSUE-20261111-007）。
///
/// rank 数值越小越优先；**项目带（100~399）恒小于全局带（400+）**，
/// 「项目层永远最高优先级」不变量不得被仓库根或自定义根破坏。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRootSpec {
    /// 作用域：`Global` = 用户自有域（允许符号链接逃逸）；`Project` = 仓库内（严格 canonical 包含）。
    pub scope: AgentScope,
    /// 技能根目录本身（其下直接是各技能子目录）。
    pub dir: PathBuf,
    /// 注入与去重优先级。
    pub rank: u16,
    /// 项目级根的 canonical 包含上界（仓库根 / 会话根）；全局根为 `None`。
    pub containment_base: Option<PathBuf>,
}

/// 项目带 rank：会话根（cwd）三层目录，沿用 ADR 0045 冻结值（`.dsh` → `.agents` → `.claude`）。
const SKILL_RANK_WORKSPACE_DSH: u16 = 100;
const SKILL_RANK_WORKSPACE_AGENTS: u16 = 200;
const SKILL_RANK_WORKSPACE_CLAUDE: u16 = 300;
/// 项目带 rank：仓库根（`.git` 上探）三层——必须整体劣于会话根三层，
/// 才满足 dsh 的「近者覆盖远者」（exact scope 优于 ancestor）。
const SKILL_RANK_REPO_DSH: u16 = 350;
const SKILL_RANK_REPO_AGENTS: u16 = 360;
const SKILL_RANK_REPO_CLAUDE: u16 = 370;
/// 全局带 rank：自定义技能根起始值（`450 + index`，封顶 499）。
///
/// 落在全局带兜底段：劣于产品自有根（400），优于 `~/.dsh`(500) / `~/.agents`(510) /
/// `~/.claude`(520)，即 dsh 的「customSkillDirs 优于用户全局根」语义。
const SKILL_RANK_CUSTOM_BASE: u16 = 450;
/// `.git` 上探的最大层数（防御病态深路径上的无界 IO）。
const SKILL_GIT_ROOT_MAX_ANCESTORS: usize = 32;
/// 项目内技能目录（相对所属根）：顺序即同层内的优先级。
const PROJECT_SKILL_DIRS: [&str; 3] = [".dsh/skills", ".agents/skills", ".claude/skills"];

/// 汇总 Skills 根目录与注入 rank：全局根在前，项目级目录在后（更高优先级）。
///
/// 这是技能根的**唯一枚举**：`scan_skills*`（可见性）与
/// [`crate::path_permission::trusted_skill_roots_with_policy`]（可加载性）都消费它，
/// 不允许任何一侧另建根清单（否则复现「列得出、载不进」的 P1-6 缺陷）。
pub fn enumerate_skill_roots(
    workspace_root: &Path,
    global_homes: &[PathBuf],
    custom_skill_dirs: &[PathBuf],
) -> Vec<SkillRootSpec> {
    let mut specs = enumerate_global_skill_roots(global_homes, custom_skill_dirs);
    specs.extend(enumerate_project_skill_roots(workspace_root));
    specs
}

/// 全局（用户级）技能根：全局根 `skills/` + `~/.dsh/skills` + 自定义技能根。
///
/// - 全局根来自调用方给出的 `global_homes`（默认入口为 [`resolve_global_agent_homes`]），
///   rank 由 `GlobalRootIdentity::rank` 决定；
/// - `~/.dsh/skills` 在此单独补齐：它只作为**技能根**参与发现（rank=500，兑现声明表），
///   不进入宪法分层，避免既有提示词基线因新增全局指令层而漂移；
/// - 自定义根（[`PONY_AGENT_SKILL_DIRS_ENV`]）按用户自有域处理（允许符号链接逃逸），rank 落 450+。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
pub fn enumerate_global_skill_roots(
    global_homes: &[PathBuf],
    custom_skill_dirs: &[PathBuf],
) -> Vec<SkillRootSpec> {
    // 身份解析（env / home_dir / 已知全局根）在一次枚举内只采样一次，
    // 保证 rank 是本次枚举的纯函数快照，不会在中途因 env 变化而漂移。
    let identity = GlobalRootIdentity::snapshot();
    let mut specs: Vec<SkillRootSpec> = Vec::new();
    for (index, home) in global_homes.iter().enumerate() {
        push_skill_root(
            &mut specs,
            AgentScope::Global,
            home.join("skills"),
            identity.rank(home, index),
            None,
        );
    }
    if let Some(home_dir) = identity.home_dir.as_deref() {
        let dsh_home = home_dir.join(".dsh");
        push_skill_root(
            &mut specs,
            AgentScope::Global,
            dsh_home.join("skills"),
            identity.rank(&dsh_home, global_homes.len()),
            None,
        );
    }
    for (index, dir) in custom_skill_dirs.iter().enumerate() {
        let rank = SKILL_RANK_CUSTOM_BASE.saturating_add(index.min(49) as u16);
        push_skill_root(&mut specs, AgentScope::Global, dir.clone(), rank, None);
    }
    specs
}

/// 项目（仓库内）技能根：仓库根（`.git` 上探）三层 + 会话根三层。
///
/// 上探只停在**最近的含 `.git` 的目录**（文件形态同样成立，兼容 worktree / submodule），
/// 命中不到即退回会话根单层——不会把 `~` 或 `/` 当项目根去收罗系统目录。
pub fn enumerate_project_skill_roots(workspace_root: &Path) -> Vec<SkillRootSpec> {
    let mut specs: Vec<SkillRootSpec> = Vec::new();
    if let Some(repo_root) = find_git_root(workspace_root).filter(|root| root != workspace_root) {
        push_project_level(
            &mut specs,
            &repo_root,
            [
                SKILL_RANK_REPO_DSH,
                SKILL_RANK_REPO_AGENTS,
                SKILL_RANK_REPO_CLAUDE,
            ],
        );
    }
    push_project_level(
        &mut specs,
        workspace_root,
        [
            SKILL_RANK_WORKSPACE_DSH,
            SKILL_RANK_WORKSPACE_AGENTS,
            SKILL_RANK_WORKSPACE_CLAUDE,
        ],
    );
    specs
}

/// 由 `start` 向上探测最近的 `.git`（目录或文件形态）。
///
/// 上探上限 `SKILL_GIT_ROOT_MAX_ANCESTORS` 层；未命中返回 `None`。
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    let mut hops = 0usize;
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        if hops >= SKILL_GIT_ROOT_MAX_ANCESTORS {
            return None;
        }
        hops += 1;
        current = dir.parent();
    }
    None
}

/// 把一个根的三层目录按给定 rank 追加进枚举（`containment_base` = 该根自身）。
fn push_project_level(specs: &mut Vec<SkillRootSpec>, base: &Path, ranks: [u16; 3]) {
    for (dir, rank) in PROJECT_SKILL_DIRS.iter().zip(ranks) {
        push_skill_root(
            specs,
            AgentScope::Project,
            base.join(dir),
            rank,
            Some(base.to_path_buf()),
        );
    }
}

/// 全局根身份快照：`$PONY_AGENT_HOME`、`home_dir` 与已知产品全局根**同一扫描内单次采样**；
/// 跨调用允许随环境变化（环境变了 rank 也随之变化，属预期行为）。
///
/// 冻结 rank 表：`$PONY_AGENT_HOME/skills`（及产品自有根）=400、`~/.dsh/skills`=500、
/// `~/.agents/skills`=510、`~/.claude/skills`=520；项目带 `.dsh`=100 / `.agents`=200 /
/// `.claude`=300。无法识别身份的注入根按 `450 + index`（`index` 上限 49）兜底，
/// 恒落在全局带内，不得越过 500/510/520。
struct GlobalRootIdentity {
    env_home: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    known: Vec<PathBuf>,
}

impl GlobalRootIdentity {
    /// 单次采样：环境变量与系统目录只在本函数里读取一次，之后 rank 为纯函数。
    fn snapshot() -> Self {
        let env_home = std::env::var_os(PONY_AGENT_HOME_ENV)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty());
        let home_dir = dirs::home_dir();
        let config_dir = dirs::config_dir();
        let known = resolve_global_agent_homes_from(
            env_home.as_deref(),
            config_dir.as_deref(),
            home_dir.as_deref(),
        );
        Self {
            env_home,
            home_dir,
            known,
        }
    }

    /// 基于本次快照计算单个全局根的注入 rank（越小越优先）；不再读取环境状态。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    fn rank(&self, home: &Path, index: usize) -> u16 {
        if let Some(env) = self.env_home.as_deref() {
            if home == env {
                return 400;
            }
        }
        if let Some(home_dir) = self.home_dir.as_deref() {
            if home == home_dir.join(".dsh") {
                return 500;
            }
            if home == home_dir.join(".agents") {
                return 510;
            }
            if home == home_dir.join(".claude") {
                return 520;
            }
        }
        // 产品自有全局根（config_dir/pony-agent）与 `$PONY_AGENT_HOME` 同属产品带。
        if self.known.iter().any(|candidate| candidate == home) {
            return 400;
        }

        450u16.saturating_add(index.min(49) as u16)
    }
}

fn push_skill_root(
    specs: &mut Vec<SkillRootSpec>,
    scope: AgentScope,
    dir: PathBuf,
    rank: u16,
    containment_base: Option<PathBuf>,
) {
    if !dir.is_dir() || specs.iter().any(|existing| existing.dir == dir) {
        return;
    }
    specs.push(SkillRootSpec {
        scope,
        dir,
        rank,
        containment_base,
    });
}

#[path = "workspace_hotloader_constitution.rs"]
mod constitution;
pub use self::constitution::{
    ConstitutionBudgetReport, ConstitutionOmissionReason, OmittedConstitutionLayer,
    TruncatedConstitutionLayer,
};
use self::constitution::render_constitution_with_budget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillScanChangeState {
    Unchanged,
    Changed,
}

fn collect_trusted_skill_roots(
    workspace_root: &Path,
    global_homes: &[PathBuf],
    custom_skill_dirs: &[PathBuf],
) -> Vec<(AgentScope, PathBuf, u16, bool, bool)> {
    let mut scan_roots: Vec<(AgentScope, PathBuf, u16, bool, bool)> = Vec::new();
    let mut seen_canonical_roots: HashSet<PathBuf> = HashSet::new();
    for spec in enumerate_skill_roots(workspace_root, global_homes, custom_skill_dirs) {
        let SkillRootSpec {
            scope,
            dir: base_dir,
            rank,
            containment_base,
        } = spec;
        // D1：全局根（用户自有域）允许符号链接解析到根外；项目根保持严格包含。
        let allow_symlink_escape = scope == AgentScope::Global;
        let canonical_root = base_dir.canonicalize().ok();
        let root_trusted = if allow_symlink_escape {
            true
        } else {
            // 项目根自身不得经符号链接逃出**所属项目域**：仓库根技能以仓库根为上界，
            // 会话根技能以会话根为上界（workspace 内容是不可信输入）。
            let base = containment_base
                .as_deref()
                .unwrap_or(workspace_root)
                .canonicalize()
                .ok();
            match (base, canonical_root.as_ref()) {
                (Some(base), Some(canonical_root)) => canonical_root.starts_with(&base),
                _ => false,
            }
        };
        // P2-3：同一物理根只扫描一次（保留先出现的 rank，即更高优先级那个）。
        if let Some(canonical_root) = canonical_root {
            if !seen_canonical_roots.insert(canonical_root) {
                continue;
            }
        }
        scan_roots.push((scope, base_dir, rank, allow_symlink_escape, root_trusted));
    }
    scan_roots
}

fn dedupe_skill_candidates(
    candidates: Vec<(HotloadedSkill, PathBuf)>,
    mut omitted: Vec<SkillOmission>,
) -> SkillScanReport {
    let mut winners: BTreeMap<String, (HotloadedSkill, PathBuf)> = BTreeMap::new();
    for (skill, canonical) in candidates {
        match winners.entry(skill.name.clone()) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let challenger_wins = {
                    let (existing, existing_canonical) = entry.get();
                    skill.rank < existing.rank
                        || (skill.rank == existing.rank && canonical < *existing_canonical)
                };
                if challenger_wins {
                    let (loser, _) = entry.insert((skill, canonical));
                    omitted.push(SkillOmission {
                        name: loser.name,
                        reason: SkillOmissionReason::DuplicateName,
                        path: loser.path,
                    });
                } else {
                    omitted.push(SkillOmission {
                        name: skill.name,
                        reason: SkillOmissionReason::DuplicateName,
                        path: skill.path,
                    });
                }
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((skill, canonical));
            }
        }
    }
    let merged: Vec<HotloadedSkill> = winners
        .into_values()
        .map(|(skill, _canonical)| skill)
        .collect();

    // 诊断项确定性排序并去掉完全重复项（同一 root 重复到达时不产生双份噪音）。
    omitted.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.reason.cmp(&right.reason))
            .then(left.path.cmp(&right.path))
    });
    omitted.dedup();

    SkillScanReport {
        skills: merged,
        omitted,
    }
}

#[path = "workspace_hotloader_frontmatter.rs"]
mod frontmatter;
pub use self::frontmatter::{parse_skill_extras, parse_skill_metadata, SkillExtras};
use self::frontmatter::{flatten_single_line, truncate_description};

/// 超限技能名的有界读取（wave-58 F2-5 / D3）：只读 frontmatter 前缀取 `name`。
///
/// 用于 `too_large` 的 omitted 记录 —— 该候选已通过信任判定（受信根内的普通文件），
/// 因此可以有界读取前缀；读不到真实 name 时由调用方回落目录名。
pub(crate) fn skill_name_from_frontmatter_prefix(skill_file: &Path) -> Option<String> {
    let (_fingerprint, content) =
        FileFingerprint::compute_bounded(skill_file, SKILL_FRONTMATTER_READ_LIMIT)?;
    let (name, _description, _user_invocable, _allowed_tools, _disable_model, _model_inv) =
        parse_skill_metadata(&content, "");
    if name.trim().is_empty() {
        None
    } else {
        Some(name)
    }
}

impl WorkspaceHotloader {
    /// 带预算的宪法解析（wave-42 / PA-150）。
    ///
    /// 契约：
    /// - 单层文件超过 `max_source_bytes` 时**有界读取**（不整份入内存）：最高优先级层
    ///   截断保留首部，低优先级层整层省略并计入 `omitted`；
    /// - 预算按**渲染后字节**计（含 `## ... (<path>)` 标题、层间空行、`omitted` 行），
    ///   两遍法先定保留集合再渲染，保证 `rendered.len() <= max_bytes` 严格成立；
    /// - **最高优先级层永不整层丢弃**（无论 Project 还是 Global）：放不下时按 UTF-8
    ///   边界截断正文并追加 `truncated <path>` 标记；预算极小时退化为不超过上限的摘要；
    /// - 低优先级层从低到高逐层省略，每个省略层在末尾按优先级高→低追加 `omitted <path>`；
    /// - 未被省略/截断的层沿用 `render_constitution` 的既有格式（默认预算下与
    ///   `resolve_constitution_with_globals` 字节完全一致）。
    pub fn resolve_constitution_with_budget<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
    ) -> Option<(String, bool)> {
        let sources = discover_constitution_sources(workspace_root.as_ref(), global_homes);
        if sources.is_empty() {
            return None;
        }

        let (snapshots, layers, hit) =
            self.load_constitution_layers(&sources, budget.max_source_bytes);
        if layers.is_empty() {
            // 全部来源读取失败：与既有行为一致，视为无可注入内容（不伪造 omitted）。
            return None;
        }

        let (rendered, report) =
            render_constitution_with_budget(&snapshots, layers, budget.max_bytes);
        // 结构化诊断：预算裁决不是静默行为，省略/截断/硬裁剪都要在可观测面留痕。
        if !report.is_empty() {
            tracing::warn!(
                target: "hotloader",
                omitted = report.omitted.len(),
                duplicated = report
                    .omitted
                    .iter()
                    .filter(|entry| entry.reason == ConstitutionOmissionReason::DuplicateContent)
                    .count(),
                oversized = report
                    .omitted
                    .iter()
                    .filter(|entry| entry.reason == ConstitutionOmissionReason::OversizedSource)
                    .count(),
                budget_exceeded = report
                    .omitted
                    .iter()
                    .filter(|entry| entry.reason == ConstitutionOmissionReason::BudgetExceeded)
                    .count(),
                truncated = report.truncated.is_some(),
                truncated_original_bytes = report.truncated.as_ref().map_or(0, |t| t.original_bytes),
                truncated_included_bytes = report.truncated.as_ref().map_or(0, |t| t.included_bytes),
                clamped = report.clamped,
                "[pony-agent][hotloader] 宪法预算裁决：省略/截断/硬裁剪已发生"
            );
        }
        Some((rendered, hit))
    }

    /// 带预算的 Skills 扫描（wave-42 / PA-150）：注入字节总量受 `max_bytes` 约束，
    /// 超限时从**最低优先级**技能开始丢弃（rank 大者先出局，同 rank 全局层先出局）。
    pub fn scan_skills_with_budget<P: AsRef<Path>>(
        &self,
        workspace_root: P,
        global_homes: &[PathBuf],
        budget: InstructionBudget,
    ) -> (Vec<HotloadedSkill>, bool) {
        let (skills, hit) = self.scan_skills_with_globals(workspace_root, global_homes);
        (apply_skill_injection_budget(skills, budget), hit)
    }
}

/// 单个技能在静态前缀里占用的注入字节数（`- `name` [scope]: description`）。
fn skill_injection_cost(skill: &HotloadedSkill) -> usize {
    skill.name.len() + skill.scope.as_str().len() + skill.description.len() + 8
}

/// 由 cwd 向上探测 `marker` 定位项目根，`bound` 为不可越过的上界。
///
/// - `marker` 可以是文件或目录（`.git` 的 worktree/submodule 形态即为文件）；
/// - 探测包含 `bound` 自身，但绝不越过它（bound 之上不再探测）；
/// - 未命中返回 `bound`。
pub fn find_project_root(cwd: &Path, marker: &str, bound: &Path) -> PathBuf {
    let mut current = cwd.to_path_buf();
    loop {
        if current.join(marker).exists() {
            return current;
        }
        if current == bound {
            return bound.to_path_buf();
        }
        // 只在 bound 之内（含 bound）继续上爬；越界即停在 bound。
        match current.parent() {
            Some(parent) if parent != current && parent.starts_with(bound) => {
                current = parent.to_path_buf();
            }
            _ => return bound.to_path_buf(),
        }
    }
}

/// 生成 root→cwd 的祖先目录链（含两端，浅→深）。
///
/// `root == cwd` 时返回单元素；若 `cwd` 不在 `root` 之下，仍保证链首为 `root`、链尾为 `cwd`。
pub fn ancestor_chain(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = vec![cwd.to_path_buf()];
    let mut current = cwd.to_path_buf();
    while current != root {
        match current.parent() {
            Some(parent) if parent != current && parent.starts_with(root) => {
                chain.push(parent.to_path_buf());
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }
    chain.reverse();
    if chain.first().map(PathBuf::as_path) != Some(root) {
        chain.insert(0, root.to_path_buf());
    }
    chain
}

#[cfg(test)]
#[path = "workspace_hotloader_tests.rs"]
mod tests;

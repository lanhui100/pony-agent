//! 宪法层去重、预算裁决与渲染无状态模块。

use super::{AgentScope, ConstitutionLayer, ConstitutionSourceSnapshot};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 按 UTF-8 字符边界截断到不超过 `max_bytes`（避免切裂多字节字符）。
///
/// 截断后的文本由调用方追加 `truncated <path>` 标记。
pub(super) fn truncate_at_char_boundary(content: &str, max_bytes: usize) -> &str {
    if content.len() <= max_bytes {
        return content;
    }
    let mut end = max_bytes;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    &content[..end]
}

/// 内容去重归一化：整体 trim + 逐行 trim。
///
/// 逐行 trim 用于抹平「同文不同缩进/行尾空白」的形态差异（例如全局模板与项目
/// 副本仅空行/行尾空格不同），使 trim 后相同的层可被识别为同一份。
pub(super) fn normalize_constitution_content(content: &str) -> String {
    content
        .trim()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 渲染多层宪法内容。
///
/// 只有一个项目层时返回原始字节（与既有单文件行为完全一致）；多层级时按
/// 全局→项目的顺序拼接，并为每层标注作用域与来源路径。
pub(super) fn render_constitution(layers: &[&ConstitutionLayer]) -> String {
    if layers.len() == 1 && layers[0].scope == AgentScope::Project {
        return layers[0].content.clone();
    }

    let mut rendered = String::new();
    for layer in layers {
        if !rendered.is_empty() {
            rendered.push_str("\n\n");
        }
        let heading = match layer.scope {
            AgentScope::Global => "Global user-level instructions",
            AgentScope::Project => "Project instructions",
        };
        let _ = std::fmt::Write::write_fmt(
            &mut rendered,
            format_args!("## {} ({})\n", heading, layer.source_path.display()),
        );
        rendered.push_str(layer.content.trim_end());
    }
    rendered
}

/// 预算渲染候选层（`candidates` 顺序 = 渲染顺序 = 优先级从低到高）。
/// 宪法层被省略的原因（预算裁决的**机器账**，不进模型可见文本）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstitutionOmissionReason {
    /// trim 后与更高优先级层同文，被去重丢弃（不产生 `omitted` 文本标记，历史行为）。
    DuplicateContent,
    /// 单文件超过 `max_source_bytes` 且非最高优先级层，整层省略。
    OversizedSource,
    /// 渲染后超预算，按低→高优先级逐层省略。
    BudgetExceeded,
}

impl ConstitutionOmissionReason {
    /// 稳定诊断串（可观测面与测试断言共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DuplicateContent => "duplicate_content",
            Self::OversizedSource => "oversized_source",
            Self::BudgetExceeded => "budget_exceeded",
        }
    }
}

/// 一条被省略的宪法层。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmittedConstitutionLayer {
    pub path: PathBuf,
    pub reason: ConstitutionOmissionReason,
}

/// 最高优先级层被截断的机器账。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncatedConstitutionLayer {
    pub path: PathBuf,
    /// 正文原始字节数（截断前）。
    pub original_bytes: usize,
    /// 实际保留的正文字节数（不含 `truncated <path>` 标记）。
    pub included_bytes: usize,
}

/// 宪法预算裁决的结构化报告。
///
/// 背景（backlog B142 / item-5）：模型可见文本里只有 `omitted <path>` / `truncated <path>`
/// 两种字符串标记，调用方与可观测面无法知道**为什么**省略、省了多少字节、去重丢掉了哪些层。
/// 本报告只做观测与测试，不改变任何模型可见字节。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConstitutionBudgetReport {
    /// 被省略的层（去重 / 超源文件上限 / 超预算），按裁决顺序记录。
    pub omitted: Vec<OmittedConstitutionLayer>,
    /// 最高优先级层的截断记录（未发生截断时为 `None`）。
    pub truncated: Option<TruncatedConstitutionLayer>,
    /// 是否走到最后一步「极限预算硬裁剪」（连标题与标记都放不下）。
    pub clamped: bool,
}

impl ConstitutionBudgetReport {
    /// 是否发生了任何非默认裁决。
    pub fn is_empty(&self) -> bool {
        self.omitted.is_empty() && self.truncated.is_none() && !self.clamped
    }
}

struct BudgetCandidate {
    source_index: usize,
    layer: ConstitutionLayer,
    oversized: bool,
    kept: bool,
}

/// 跨层去重标记：`true` 表示保留最高优先级的一份。
///
/// 逆序扫描（高优先级在前）保证「后出现者胜」；超限层的正文只是文件首部，
/// 不参与内容判等、也不会被去重丢弃。
fn dedupe_keep_flags(candidates: &[BudgetCandidate]) -> Vec<bool> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut keep = vec![true; candidates.len()];
    for (index, candidate) in candidates.iter().enumerate().rev() {
        if candidate.oversized {
            continue;
        }
        let key = normalize_constitution_content(&candidate.layer.content);
        if !seen.insert(key) {
            keep[index] = false;
        }
    }
    keep
}

/// 按既定格式拼装：保留层走 `render_constitution`，被省略层在末尾按优先级高→低
/// 追加 `omitted <path>`。
fn compose_constitution(candidates: &[BudgetCandidate]) -> String {
    let kept: Vec<&ConstitutionLayer> = candidates
        .iter()
        .filter(|candidate| candidate.kept)
        .map(|candidate| &candidate.layer)
        .collect();
    let mut rendered = render_constitution(&kept);

    let mut omitted: Vec<&BudgetCandidate> = candidates
        .iter()
        .filter(|candidate| !candidate.kept)
        .collect();
    omitted.sort_by(|left, right| right.source_index.cmp(&left.source_index));
    for candidate in omitted {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        let _ = std::fmt::Write::write_fmt(
            &mut rendered,
            format_args!("omitted {}", candidate.layer.source_path.display()),
        );
    }
    rendered
}

/// 预算内渲染：先按渲染后字节定保留集合（必要时截断最高优先级层），再输出。
///
/// 返回 `(模型可见文本, 结构化报告)`；文本与历史实现逐字节一致，报告只做观测。
pub(super) fn render_constitution_with_budget(
    snapshots: &[ConstitutionSourceSnapshot],
    layers: Vec<ConstitutionLayer>,
    max_bytes: usize,
) -> (String, ConstitutionBudgetReport) {
    let source_index: HashMap<&Path, usize> = snapshots
        .iter()
        .enumerate()
        .map(|(index, snapshot)| (snapshot.path.as_path(), index))
        .collect();

    let mut candidates: Vec<BudgetCandidate> = layers
        .into_iter()
        .map(|layer| {
            let index = source_index
                .get(layer.source_path.as_path())
                .copied()
                .unwrap_or(0);
            let oversized = snapshots
                .get(index)
                .is_some_and(|snapshot| snapshot.oversized);
            BudgetCandidate {
                source_index: index,
                layer,
                oversized,
                kept: true,
            }
        })
        .collect();

    let mut report = ConstitutionBudgetReport::default();

    // 1) 跨层去重：trim 后同文只保留最高优先级一份，被丢弃者不产生 omitted 文本标记，
    //    但记账到报告（`DuplicateContent`）：否则「少注入了一整份规则」在观测面上不可见。
    let keep_flags = dedupe_keep_flags(&candidates);
    let mut cursor = 0usize;
    candidates.retain(|candidate| {
        let keep = keep_flags[cursor];
        if !keep {
            report.omitted.push(OmittedConstitutionLayer {
                path: candidate.layer.source_path.clone(),
                reason: ConstitutionOmissionReason::DuplicateContent,
            });
        }
        cursor += 1;
        keep
    });

    // 2) 低优先级超 `max_source_bytes` 的层整层省略；最高优先级层保留首部待预算裁决。
    let top_source_index = candidates
        .iter()
        .filter(|candidate| candidate.kept)
        .map(|candidate| candidate.source_index)
        .max()
        .unwrap_or(usize::MAX);
    let oversized_victims: Vec<PathBuf> = candidates
        .iter()
        .filter(|candidate| candidate.oversized && candidate.source_index != top_source_index)
        .map(|candidate| candidate.layer.source_path.clone())
        .collect();
    for candidate in &mut candidates {
        if candidate.oversized && candidate.source_index != top_source_index {
            candidate.kept = false;
        }
    }
    report.omitted.extend(oversized_victims.into_iter().map(|path| {
        OmittedConstitutionLayer {
            path,
            reason: ConstitutionOmissionReason::OversizedSource,
        }
    }));

    // 3) 从最低优先级保留层开始逐层省略，直到渲染后字节落入预算。
    let mut rendered = compose_constitution(&candidates);
    while rendered.len() > max_bytes {
        // 最低优先级 = 候选列表最靠前（source_index 最小）的保留层。
        let victim = candidates
            .iter()
            .position(|candidate| candidate.kept && candidate.source_index != top_source_index);
        match victim {
            Some(index) => {
                report.omitted.push(OmittedConstitutionLayer {
                    path: candidates[index].layer.source_path.clone(),
                    reason: ConstitutionOmissionReason::BudgetExceeded,
                });
                candidates[index].kept = false;
                rendered = compose_constitution(&candidates);
            }
            None => break,
        }
    }

    // 4) 最高优先级层永不整层丢弃：UTF-8 边界截断 + `truncated <path>` 标记。
    if rendered.len() > max_bytes {
        if let Some(top) = candidates.iter().rposition(|candidate| candidate.kept) {
            let original = candidates[top].layer.content.clone();
            candidates[top].layer.content.clear();
            let envelope_len = compose_constitution(&candidates).len();
            let marker = format!("truncated {}", candidates[top].layer.source_path.display());
            let available = max_bytes
                .saturating_sub(envelope_len)
                .saturating_sub(marker.len() + 1);
            let mut content =
                String::with_capacity(available.min(original.len()) + marker.len() + 1);
            content.push_str(truncate_at_char_boundary(&original, available));
            content.push('\n');
            content.push_str(&marker);
            report.truncated = Some(TruncatedConstitutionLayer {
                path: candidates[top].layer.source_path.clone(),
                original_bytes: original.len(),
                included_bytes: content.len() - marker.len() - 1,
            });
            candidates[top].layer.content = content;
            rendered = compose_constitution(&candidates);
        }
    }

    // 5) 极限预算（连标题/标记都放不下）：退化为不超过 max_bytes 的截断摘要。
    if rendered.len() > max_bytes {
        rendered = clamp_to_budget(&rendered, max_bytes);
        report.clamped = true;
    }
    (rendered, report)
}

/// 硬裁剪到 `max_bytes` 以内的截断摘要（UTF-8 安全，尾部以 `...` 标记）。
pub(super) fn clamp_to_budget(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= 3 {
        return ".".repeat(max_bytes);
    }
    let mut clamped = truncate_at_char_boundary(text, max_bytes - 3).to_string();
    clamped.push_str("...");
    clamped
}

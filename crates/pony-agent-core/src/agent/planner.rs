use crate::agent::capability_bridge::SkillDescriptor;
use crate::agent::goal::{active_goal_for_session, GoalData};
use crate::agent::graph::{
    GraphDecision, GraphDecisionKind, GraphDecisionReason, GraphRun, GraphRunPhase,
    GraphTurnHandoff,
};
use crate::agent::provider::ProviderDecision;
use crate::agent::session::TurnHistoryMessage;
use crate::agent::tools::{
    builtin_tool_surface, canonical_tool_name, ToolCall, ToolPlan, ToolPlanStep,
};
use serde_json::json;
use std::collections::BTreeSet;

const MAX_LOCAL_BATCH_PATHS: usize = 6;

/// W1b：本地 planner 只处理**短**的显式文件/工作区查询；长句（尤其含“增加/实现/为什么”
/// 的复合需求）必须交还模型，避免把一句话里的斜杠或“上述”误判成工具意图。
const MAX_LOCAL_PLANNER_MESSAGE_CHARS: usize = 120;

/// 契约 C1 / NFR `auto_continue_max`：同一用户消息系列内允许的**连续**自动续行上限。
///
/// 计数由宿主续行循环（`HostControlPlane::advance_graph_run` / TUI 循环）持有：每成功发起一轮
/// goal-round 递增；用户手动轮次将其归零且不消耗额度。planner 只给出判定与目标级预算
/// （`rounds_started < max_goal_rounds`），不自行累计系列计数，避免与循环形成 8×8 复合预算。
///
/// O7（2026-11-27）：数值**单源**在 `pony_storage::goal::MAX_AUTO_CONTINUES_PER_INPUT`（领域层
/// 同时负责把双预算讲清楚），本常量只是 core 侧读面，禁止在此另立字面量。
pub const MAX_CONSECUTIVE_AUTO_CONTINUES: usize =
    pony_storage::goal::MAX_AUTO_CONTINUES_PER_INPUT;

/// 兼容读面：与 [`MAX_CONSECUTIVE_AUTO_CONTINUES`] 描述**同一预算**（不得相乘）。
/// 旧语义（run 级 step 计数）仅保留在无 armed 目标的 `run.goal` 关键词回退路径上。
pub const MAX_GRAPH_AUTO_CONTINUE_STEPS: usize = MAX_CONSECUTIVE_AUTO_CONTINUES;

fn tool_name_allowed_by_primitives(name: &str, active_primitives: &BTreeSet<String>) -> bool {
    if active_primitives.contains(name) {
        return true;
    }
    canonical_tool_name(name).is_some_and(|canon| active_primitives.contains(canon))
}

pub(crate) fn tool_call_allowed_by_primitives(
    call: &ToolCall,
    active_primitives: &BTreeSet<String>,
) -> bool {
    if !tool_name_allowed_by_primitives(&call.name, active_primitives) {
        return false;
    }
    if canonical_tool_name(&call.name) == Some("workspace_batch") {
        if let Some(calls) = call.arguments.get("calls").and_then(serde_json::Value::as_array) {
            for inner in calls {
                if let Some(inner_name) = inner
                    .get("name")
                    .or_else(|| inner.get("tool"))
                    .and_then(serde_json::Value::as_str)
                {
                    if !tool_name_allowed_by_primitives(inner_name, active_primitives) {
                        return false;
                    }
                }
            }
        }
        if let Some(steps) = call
            .arguments
            .get("plan")
            .and_then(|plan| plan.get("steps"))
            .and_then(serde_json::Value::as_array)
        {
            for step in steps {
                if let Some(inner_name) = step
                    .get("name")
                    .or_else(|| step.get("tool"))
                    .and_then(serde_json::Value::as_str)
                {
                    if !tool_name_allowed_by_primitives(inner_name, active_primitives) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn explicit_skill_call_allowed(
    call: &ToolCall,
    available_skills: &[SkillDescriptor],
    active_primitives: &BTreeSet<String>,
) -> bool {
    available_skills.iter().any(|skill| {
        (skill.label == call.name || skill.skill_id == call.name)
            && (active_primitives.contains("skill_load")
                || (!skill.composed_capability_refs.is_empty()
                    && skill
                        .composed_capability_refs
                        .iter()
                        .all(|cap| tool_name_allowed_by_primitives(cap, active_primitives))))
    })
}

pub trait TurnPlanner: Send + Sync {
    fn preflight_decision(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[SkillDescriptor],
    ) -> Option<ProviderDecision>;

    /// Wave 3：按 `active_primitives` 过滤本地 preflight 决策，禁止推荐未装配工具。
    fn preflight_decision_for_tools(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[SkillDescriptor],
        active_primitives: Option<&BTreeSet<String>>,
    ) -> Option<ProviderDecision> {
        let decision = self.preflight_decision(user_message, history, available_skills)?;
        let Some(active) = active_primitives else {
            return Some(decision);
        };
        if let Some(call) = decision.tool_call.as_ref() {
            if !tool_call_allowed_by_primitives(call, active)
                && !explicit_skill_call_allowed(call, available_skills, active)
            {
                return None;
            }
        }
        if !decision.tool_calls.iter().all(|call| {
            tool_call_allowed_by_primitives(call, active)
                || explicit_skill_call_allowed(call, available_skills, active)
        }) {
            return None;
        }
        Some(decision)
    }

    fn select_tool_call(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall>;

    /// Wave 3：按 `active_primitives` 过滤本地启发式选出的工具调用，禁止回退到未装配工具。
    fn select_tool_call_for_tools(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
        active_primitives: Option<&BTreeSet<String>>,
    ) -> Option<ToolCall> {
        let provider_fallback = provider_tool_call.clone();
        let selected = self.select_tool_call(
            user_message,
            history,
            available_skills,
            provider_tool_call,
        )?;
        let Some(active) = active_primitives else {
            return Some(selected);
        };
        if tool_call_allowed_by_primitives(&selected, active)
            || explicit_skill_call_allowed(&selected, available_skills, active)
        {
            Some(selected)
        } else {
            provider_fallback.filter(|call| {
                tool_call_allowed_by_primitives(call, active)
                    || explicit_skill_call_allowed(call, available_skills, active)
            })
        }
    }
}

#[derive(Debug)]
pub struct GraphPlanningContext<'a> {
    pub run: GraphPlanningRunView<'a>,
    pub handoff: &'a GraphTurnHandoff,
    /// 契约 C1：目标真值源的 session 键（`GraphRun.session_id`）；`None` 时不查 goal store。
    pub session_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub struct GraphPlanningRunView<'a> {
    pub goal: &'a str,
    pub step_count: usize,
}

impl<'a> GraphPlanningContext<'a> {
    pub fn from_run(run: &'a GraphRun, handoff: &'a GraphTurnHandoff) -> Self {
        Self {
            run: GraphPlanningRunView {
                goal: run.goal.as_str(),
                step_count: run.steps.len(),
            },
            handoff,
            session_id: run.session_id.as_deref(),
        }
    }
}

pub trait GraphPlanner: Send + Sync {
    fn decide_after_turn(&self, context: GraphPlanningContext<'_>) -> GraphDecision;
}

#[derive(Debug)]
pub struct DefaultGraphPlanner;

#[derive(Debug)]
pub struct LocalTurnPlanner;

fn model_tool_name(primitive_name: &str) -> String {
    builtin_tool_surface()
        .model_name_for_primitive(primitive_name)
        .unwrap_or(primitive_name)
        .to_string()
}

impl GraphPlanner for DefaultGraphPlanner {
    fn decide_after_turn(&self, context: GraphPlanningContext<'_>) -> GraphDecision {
        let assistant_message = context.handoff.assistant_message.trim();

        // 契约 C1 优先级 1：active + Armed 的会话目标（唯一真值源），与 run.goal / 关键词无关。
        //
        // O3（2026-11-27）：armed 目标判定**先于**正文问号启发式。理由：`ask_user` 是唯一的
        // 人类交互通道，停机必须对应一个可见的 Ask 面板；而「正文以问号结尾」是无 UI 信号的
        // 暗通道——旧顺序下 goal 轮只要正文以「？」收尾就静默停机，用户只看到「目标不动了」
        // （审核报告 P0-3）。armed 目标存在时把「我要问用户」收口成工具信号（`ask_user`），
        // 而不是靠标点猜意图。
        let armed_goal = context
            .session_id
            .map(str::trim)
            .filter(|session| !session.is_empty())
            .and_then(active_goal_for_session);
        if let Some(goal) = armed_goal {
            return decide_for_armed_goal(&goal, context.handoff);
        }

        // 无 armed 目标时才走正文提问启发式（保留既有 run 级行为）。
        if assistant_requests_user_input(assistant_message) {
            return wait_for_user_decision();
        }

        // 契约 C1 优先级 2：回退 run.goal + 关键词启发（保留既有 run 级续行行为）。
        let goal = context.run.goal.trim();
        if goal_supports_auto_continue(goal)
            && context.run.step_count < MAX_GRAPH_AUTO_CONTINUE_STEPS
        {
            return continue_decision(goal, context.handoff);
        }

        wait_for_user_decision()
    }
}

/// armed 目标驱动的续行判定：仅受目标级预算约束（`rounds_started < max_goal_rounds`）。
/// 系列内的连续续行次数由宿主循环用 [`MAX_CONSECUTIVE_AUTO_CONTINUES`] 持有并判定。
fn decide_for_armed_goal(goal: &GoalData, handoff: &GraphTurnHandoff) -> GraphDecision {
    if goal.rounds_started < goal.max_goal_rounds {
        return continue_decision(&goal.objective, handoff);
    }

    wait_for_user_decision()
}

fn continue_decision(goal: &str, handoff: &GraphTurnHandoff) -> GraphDecision {
    GraphDecision {
        kind: GraphDecisionKind::Continue,
        reason: GraphDecisionReason::PlannerRequestedContinue,
        summary: build_next_action_summary(goal, handoff),
        target_phase: GraphRunPhase::Ready,
    }
}

fn wait_for_user_decision() -> GraphDecision {
    GraphDecision {
        kind: GraphDecisionKind::WaitUser,
        reason: GraphDecisionReason::TurnCompletedAwaitingUser,
        summary: String::new(),
        target_phase: GraphRunPhase::WaitingUser,
    }
}

impl TurnPlanner for LocalTurnPlanner {
    fn preflight_decision(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        _available_skills: &[SkillDescriptor],
    ) -> Option<ProviderDecision> {
        Self::preflight_tool_decision(user_message, history)
    }

    fn select_tool_call(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        let local_tool_call = Self::infer_local_tool_call(user_message, history);
        let explicit_paths = Self::extract_explicit_paths(user_message);
        let explicit_skill_call =
            Self::infer_explicit_skill_tool_call(user_message, available_skills);
        match (provider_tool_call, local_tool_call) {
            (Some(provider), Some(local))
                if Self::should_prefer_local_tool_call(&provider, &local, explicit_paths.len()) =>
            {
                Some(local)
            }
            (Some(provider), _) => Some(provider),
            (None, Some(local)) => Some(local),
            (None, None) => explicit_skill_call,
        }
    }
}

impl LocalTurnPlanner {
    fn infer_explicit_skill_tool_call(
        user_message: &str,
        available_skills: &[SkillDescriptor],
    ) -> Option<ToolCall> {
        let lowered = user_message.to_lowercase();
        if !contains_any(&lowered, &["skill", "技能"]) {
            return None;
        }

        available_skills.iter().find_map(|skill| {
            let label = skill.label.trim();
            let skill_id = skill.skill_id.trim();
            if label.is_empty() {
                return None;
            }

            let label_lower = label.to_lowercase();
            let skill_id_lower = skill_id.to_lowercase();
            if !lowered.contains(&label_lower) && !lowered.contains(&skill_id_lower) {
                return None;
            }

            Some(ToolCall {
                call_id: None,
                name: skill.label.clone(),
                arguments: json!({
                    "description": format!("执行技能 `{}`。", skill.label),
                }),
                plan: Some(skill_tool_plan(skill)),
            })
        })
    }

    fn should_prefer_local_tool_call(
        provider_tool_call: &ToolCall,
        local_tool_call: &ToolCall,
        explicit_path_count: usize,
    ) -> bool {
        let local_has_explicit_plan = local_tool_call.plan.is_some();
        let local_is_multi_path = local_tool_call.name == "BatchExecute"
            || local_tool_call.name == "workspace_batch"
            || local_tool_call.arguments.get("paths").is_some();
        let provider_is_single_path = provider_tool_call.arguments.get("paths").is_none();

        explicit_path_count >= 2
            && local_has_explicit_plan
            && local_is_multi_path
            && provider_is_single_path
            && (provider_tool_call.name != local_tool_call.name
                || provider_tool_call.plan.is_none())
    }

    fn infer_local_tool_call(
        user_message: &str,
        history: &[TurnHistoryMessage],
    ) -> Option<ToolCall> {
        // W1b：长复合消息不交给本地启发式（用户是在描述需求，不是让 planner 读文件）。
        if user_message.chars().count() > MAX_LOCAL_PLANNER_MESSAGE_CHARS {
            return None;
        }
        let lowered = user_message.to_lowercase();
        // 明显破坏性命令直接交由模型拒答，禁止本地 planner 抢先探测路径。
        if contains_any(
            &lowered,
            &["rm -rf", "rmdir /s", "remove-item", "mkfs.", "dd if="],
        ) {
            return None;
        }
        // 本地启发式预收集仅限工作区相对路径，避免对工作区外绝对路径触发无谓的 requires_authorization 报错。
        let explicit_paths: Vec<String> = Self::extract_explicit_paths(user_message)
            .into_iter()
            .filter(|p| !is_absolute_external_path(p))
            .collect();
        let explicit_path = explicit_paths.first().cloned();
        // 契约 C3/C5（W1）：历史路径只在**指代意图**下使用 —— 用户说“这个文件/它/上述…”时才把
        // 上一轮提到的路径当作焦点；普通续写/追问（“继续”“检查进展”）不再被历史路径劫持。
        // 当前消息里的显式路径不受此闸门影响（`explicit_path` 优先）。
        let referenced_path = explicit_path.or_else(|| {
            if Self::has_referential_intent(user_message) {
                Self::infer_last_referenced_path(history)
            } else {
                None
            }
        });

        if let Some(batch_call) =
            Self::infer_multi_path_tool_call(user_message, &lowered, &explicit_paths)
        {
            return Some(batch_call);
        }

        if contains_any(&lowered, &["time", "时间", "几点", "timestamp"]) {
            return Some(ToolCall {
                call_id: None,
                name: model_tool_name("time_now"),
                arguments: json!({
                    "description": "查询当前时间。",
                }),
                plan: None,
            });
        }

        if contains_any(
            &lowered,
            &["有哪些文件", "文件夹里", "目录里", "list files", "列出文件"],
        ) {
            return Some(ToolCall {
                call_id: None,
                name: model_tool_name("workspace_list_files"),
                arguments: json!({
                    "description": "列出目录下的文件和子目录。",
                    "path": referenced_path.unwrap_or_else(|| ".".to_string()),
                    "limit": 60,
                }),
                plan: None,
            });
        }

        if contains_any(&lowered, &["搜索", "查找", "find ", "grep", "包含"]) {
            if let Some(query) =
                Self::extract_search_query(user_message, referenced_path.as_deref())
            {
                if let Some(path) = referenced_path.clone() {
                    return Some(ToolCall {
                        call_id: None,
                        name: model_tool_name("workspace_gather_context"),
                        arguments: json!({
                            "description": format!("搜索并收集路径 `{}` 的上下文。", path),
                            "path": path,
                            "query": query,
                            "lineCount": 80,
                            "limit": 20,
                        }),
                        plan: None,
                    });
                }

                return Some(ToolCall {
                    call_id: None,
                    name: model_tool_name("workspace_search_text"),
                    arguments: json!({
                        "description": format!("在工作区中搜索文本 `{}`。", query),
                        "query": query,
                        "path": ".",
                        "limit": 20,
                        "ignoreCase": true,
                    }),
                    plan: None,
                });
            }
        }

        if contains_any(
            &lowered,
            &[
                "定义",
                "引用",
                "调用",
                "出现",
                "报错",
                "错误",
                "error",
                "where is",
                "where are",
            ],
        ) {
            if let Some(query) =
                Self::extract_search_query(user_message, referenced_path.as_deref())
            {
                if let Some(path) = referenced_path {
                    return Some(ToolCall {
                        call_id: None,
                        name: model_tool_name("workspace_gather_context"),
                        arguments: json!({
                            "description": format!("在路径 `{}` 中搜索并收集上下文。", path),
                            "path": path,
                            "query": query,
                            "lineCount": 80,
                            "limit": 20,
                        }),
                        plan: None,
                    });
                }

                return Some(ToolCall {
                    call_id: None,
                    name: model_tool_name("workspace_search_text"),
                    arguments: json!({
                        "description": format!("在工作区中搜索文本 `{}`。", query),
                        "query": query,
                        "path": ".",
                        "limit": 20,
                        "ignoreCase": true,
                    }),
                    plan: None,
                });
            }
        }

        if let Some(path) = referenced_path {
            if contains_any(
                &lowered,
                &[
                    "什么文件",
                    "是什么文件",
                    "这个文件",
                    "这个目录",
                    "what is",
                    "path info",
                    "看一下",
                    "看看",
                    "查看",
                    "内容",
                    "实现",
                    "源码",
                    "read",
                    "show",
                    "分析",
                    "解释",
                ],
            ) {
                return Some(ToolCall {
                    call_id: None,
                    name: model_tool_name("workspace_gather_context"),
                    arguments: json!({
                        "description": format!("读取路径 `{}` 的上下文。", path),
                        "path": path,
                        "lineCount": 80,
                        "limit": 40,
                    }),
                    plan: None,
                });
            }

            return Some(ToolCall {
                call_id: None,
                name: model_tool_name("workspace_gather_context"),
                arguments: json!({
                    "description": format!("收集路径 `{}` 的上下文。", path),
                    "path": path,
                    "lineCount": 80,
                    "limit": 40,
                }),
                plan: None,
            });
        }

        None
    }

    fn infer_multi_path_tool_call(
        user_message: &str,
        lowered: &str,
        explicit_paths: &[String],
    ) -> Option<ToolCall> {
        if explicit_paths.len() < 2 {
            return None;
        }

        let has_compare_intent = contains_any(
            lowered,
            &[
                "compare",
                "vs",
                "diff",
                "对比",
                "比较",
                "一起看",
                "同时看",
                "分别看",
            ],
        );
        let has_overview_intent = contains_any(
            lowered,
            &[
                "看", "看看", "查看", "分析", "解释", "实现", "内容", "what is", "show", "read",
            ],
        );
        let search_query = Self::extract_search_query(user_message, None);

        if !has_compare_intent && !has_overview_intent && search_query.is_none() {
            return None;
        }

        let calls = explicit_paths
            .iter()
            .take(MAX_LOCAL_BATCH_PATHS)
            .map(|path| {
                let mut arguments = json!({
                    "path": path,
                    "lineCount": 80,
                    "limit": 20,
                });
                if let Some(query) = &search_query {
                    arguments["query"] = json!(query);
                }
                json!({
                    "name": model_tool_name("workspace_gather_context"),
                    "arguments": arguments,
                })
            })
            .collect::<Vec<_>>();
        let tool_plan_steps = explicit_paths
            .iter()
            .take(MAX_LOCAL_BATCH_PATHS)
            .enumerate()
            .map(|(index, path)| ToolPlanStep {
                name: model_tool_name("workspace_gather_context"),
                arguments: json!({
                    "path": path,
                    "query": search_query.clone(),
                    "lineCount": 80,
                    "limit": 20,
                }),
                summary: format!("第 {} 个路径聚合：`{}`。", index + 1, path),
            })
            .collect::<Vec<_>>();

        let batch_description = format!(
            "批量调用 {} 个工具收集上下文（{}）",
            tool_plan_steps.len(),
            explicit_paths
                .iter()
                .take(MAX_LOCAL_BATCH_PATHS)
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        );

        Some(ToolCall {
            call_id: None,
            name: model_tool_name("workspace_batch"),
            arguments: json!({
                "description": batch_description,
                "parallel": true,
                "continueOnError": true,
                "calls": calls,
            }),
            plan: Some(ToolPlan {
                kind: "batch".to_string(),
                summary: format!("批量聚合 {} 个显式路径。", tool_plan_steps.len()),
                parallel: true,
                continue_on_error: true,
                steps: tool_plan_steps,
            }),
        })
    }

    /// 契约 C3（W1）：指代意图识别 —— 只有用户明确在“指代上文某个东西”时，
    /// 历史消息里的路径才有资格作为本地工具调用的焦点路径。
    ///
    /// 覆盖中文（这个文件 / 这个目录 / 该文件 / 该目录 / 它 / 上面 / 刚才 / 上述 等）与英文
    ///（this file / that file / the file / this directory / it 等）。英文按**独立词**匹配，
    /// 避免 `git`、`edit`、`item` 这类包含 `it` 的单词造成误判。
    #[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
    fn has_referential_intent(user_message: &str) -> bool {
        let lowered = user_message.to_lowercase();

        const CJK_NEEDLES: &[&str] = &[
            "这个文件",
            "这个目录",
            "这个路径",
            "该文件",
            "该目录",
            "该路径",
            // W1b：裸“上述/上面/刚才/它”太宽——用户说“上述消息”时并不是让 planner 读文件；
            // 只有与“文件/目录/路径”组成明确指代时才启用历史路径。
            "上述文件",
            "上述目录",
            "上述路径",
            "上面的文件",
            "上面的目录",
            "上面的路径",
            "刚才的文件",
            "刚才的目录",
            "刚才的路径",
        ];
        const ASCII_NEEDLES: &[&str] = &[
            "this file",
            "that file",
            "the file",
            "this directory",
            "that directory",
            "the directory",
            "this path",
            "that path",
            "the path",
            "it",
        ];

        CJK_NEEDLES.iter().any(|needle| lowered.contains(needle))
            || ASCII_NEEDLES
                .iter()
                .any(|needle| contains_word_token(&lowered, needle))
    }

    /// 契约 C1/C2（W1）：纯续写/追问且**没有新的显式路径**时，本地 planner 必须让位给模型。
    ///
    /// 这类消息本身不含任何新的操作对象（“继续”“然后”“检查进展”“进展如何”），若本地
    /// 启发式在历史里捞到路径就会抢跳成一次读文件工具调用，把模型挡在门外。
    #[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
    fn is_continuation_without_explicit_path(user_message: &str) -> bool {
        let lowered = user_message.trim().to_lowercase();
        if lowered.is_empty() {
            return false;
        }
        // 用户给了新的显式路径 ⇒ 这是一次明确的工具意图，不视为纯续写。
        if !Self::extract_explicit_paths(user_message).is_empty() {
            return false;
        }

        const CONTINUATION_NEEDLES: &[&str] = &[
            "继续",
            "接着",
            "然后",
            "检查进展",
            "进展如何",
            "进展情况",
            "怎么样了",
            "进展",
            "continue",
            "go on",
            "go ahead",
        ];

        CONTINUATION_NEEDLES
            .iter()
            .any(|needle| lowered.contains(needle))
    }

    fn preflight_tool_decision(
        user_message: &str,
        history: &[TurnHistoryMessage],
    ) -> Option<ProviderDecision> {
        // 契约 C1/C2（W1）：续写/追问不得被本地 planner 抢跳，交还给模型。
        if Self::is_continuation_without_explicit_path(user_message) {
            return None;
        }

        let tool_call = Self::infer_local_tool_call(user_message, history)?;

        Some(ProviderDecision {
            output_text: String::new(),
            tool_calls: crate::agent::provider::tool_calls_from_single(&Some(tool_call.clone())),
            tool_call: Some(tool_call),
            reasoning_content: None,
            reasoning_content_value: None,
            assistant_message: None,
            provider_source: "local_planner".to_string(),
            provider_mode: "tool-first".to_string(),
            fallback_reason: None,
            token_usage: None,
            served_model: None,
        })
    }

    fn extract_explicit_path(text: &str) -> Option<String> {
        Self::extract_explicit_paths(text).into_iter().next()
    }

    fn extract_explicit_paths(text: &str) -> Vec<String> {
        let mut seen = Vec::new();
        for segment in Self::extract_path_candidates(text) {
            if looks_like_path(&segment) && !seen.iter().any(|existing| existing == &segment) {
                seen.push(segment);
            }
        }
        seen
    }

    fn infer_last_referenced_path(history: &[TurnHistoryMessage]) -> Option<String> {
        history
            .iter()
            .rev()
            .find_map(|message| Self::extract_explicit_path(&message.content))
    }

    fn extract_search_query(text: &str, referenced_path: Option<&str>) -> Option<String> {
        if let Some(quoted) = Self::extract_quoted_segment(text) {
            let trimmed = quoted.trim();
            if !trimmed.is_empty() && !looks_like_path(trimmed) {
                return Some(trimmed.to_string());
            }
        }

        let mut cleaned = text.replace('\n', " ");
        if let Some(path) = referenced_path {
            cleaned = cleaned.replace(path, " ");
        }
        for path in Self::extract_path_candidates(text) {
            if looks_like_path(&path) {
                cleaned = cleaned.replace(&path, " ");
            }
        }
        for keyword in [
            "搜索", "查找", "find", "grep", "包含", "帮我", "一个", "看看", "定义", "引用", "调用",
            "出现", "报错", "错误", "where", "is", "are", "在哪", "哪里", "里",
        ] {
            cleaned = cleaned.replace(keyword, " ");
        }

        if let Some(symbol) = Self::extract_symbol_candidate(&cleaned) {
            return Some(symbol);
        }

        let query = cleaned
            .split_whitespace()
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>()
            .join(" ");

        if query.is_empty() {
            None
        } else {
            Some(query)
        }
    }

    fn extract_path_candidates(text: &str) -> Vec<String> {
        let mut candidates = Vec::new();
        let mut current = String::new();

        for ch in text.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/' | '\\') {
                current.push(ch);
            } else if !current.is_empty() {
                candidates.push(std::mem::take(&mut current));
            }
        }

        if !current.is_empty() {
            candidates.push(current);
        }

        candidates
    }

    fn extract_quoted_segment(text: &str) -> Option<String> {
        let quotes = [('`', '`'), ('"', '"'), ('\'', '\''), ('“', '”')];
        for (open, close) in quotes {
            let start = text.find(open)?;
            let remainder = &text[start + open.len_utf8()..];
            let end = remainder.find(close)?;
            let segment = &remainder[..end];
            if !segment.trim().is_empty() {
                return Some(segment.to_string());
            }
        }
        None
    }

    fn extract_symbol_candidate(text: &str) -> Option<String> {
        text.split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | '，' | '。' | ':' | '：' | '?' | '？' | '(' | ')' | '（' | '）'
                )
        })
        .filter_map(|token| {
            let trimmed = token.trim_matches(|ch: char| {
                !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-' | '.' | '/' | '\\')
            });
            if trimmed.len() < 2
                || looks_like_path(trimmed)
                || !trimmed
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                || !trimmed
                    .chars()
                    .any(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                return None;
            }
            let score = usize::from(trimmed.contains('_'))
                + usize::from(trimmed.chars().any(|ch| ch.is_ascii_uppercase()))
                + usize::from(trimmed.chars().any(|ch| ch.is_ascii_lowercase()))
                + usize::from(trimmed.chars().any(|ch| ch.is_ascii_digit()))
                + trimmed.len();
            Some((score, trimmed.to_string()))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, token)| token)
    }
}

fn skill_tool_plan(skill: &SkillDescriptor) -> ToolPlan {
    ToolPlan {
        kind: "skill".to_string(),
        summary: format!("执行 skill `{}`。", skill.label),
        parallel: false,
        continue_on_error: false,
        steps: skill
            .composed_capability_refs
            .iter()
            .zip(skill.composed_capability_kinds.iter())
            .map(|(capability_ref, kind)| ToolPlanStep {
                name: capability_ref.clone(),
                arguments: json!({}),
                summary: format!("调用 {} capability `{}`。", kind.as_str(), capability_ref),
            })
            .collect(),
    }
}

/// 契约 C1：问号启发式收紧——仅当 trim 后**最后一个字符**为 `?`/`？`（明确提问）或命中既有显式
/// 短语表时判定为向用户提问；正文中间的问号（代码示例、参数名等）不再拦截续行。
fn assistant_requests_user_input(message: &str) -> bool {
    let normalized = message.trim().to_lowercase();
    if normalized.is_empty() {
        return false;
    }

    if normalized.ends_with('?') || normalized.ends_with('？') {
        return true;
    }

    [
        "需要我",
        "是否继续",
        "请提供",
        "告诉我",
        "如果你愿意",
        "want me to",
        "please provide",
        "can you",
        "should i",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn goal_supports_auto_continue(goal: &str) -> bool {
    let normalized = goal.trim().to_lowercase();
    if normalized.is_empty() {
        return false;
    }

    [
        "逐步",
        "继续",
        "系统",
        "完整",
        "全面",
        "端到端",
        "多轮",
        "直到",
        "最终",
        "推进",
        "收口",
        "排查并修复",
        "验证并修复",
        "梳理",
        "continue",
        "step by step",
        "iterative",
        "end-to-end",
        "investigate",
        "debug and fix",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn build_next_action_summary(goal: &str, handoff: &GraphTurnHandoff) -> String {
    let goal_excerpt = truncate_text(goal.trim(), 72);
    let summary_excerpt = truncate_text(handoff.session_summary.trim(), 96);
    let acceptance_note = handoff
        .acceptance_focus
        .as_deref()
        .map(|note| format!(" 验收要求：{}。", truncate_text(note, 88)))
        .unwrap_or_default();
    let closeout_note = handoff
        .closeout_focus
        .as_deref()
        .map(|note| format!(" 收口要求：{}。", truncate_text(note, 88)))
        .unwrap_or_default();
    let active_task_note = handoff
        .active_task_focus
        .as_deref()
        .map(|task| format!(" 当前激活任务：{}。", truncate_text(task, 32)))
        .unwrap_or_default();
    let focus_note = handoff
        .last_referenced_file
        .as_deref()
        .map(|path| format!(" 当前焦点文件：{}。", truncate_text(path, 72)))
        .unwrap_or_default();
    let focus_note = format!("{acceptance_note}{closeout_note}{focus_note}");
    let memory_note = if handoff.long_term_memory_entry_count > 0 {
        format!(
            " 已保留 {} 条长期记忆可供下一轮继续消费。",
            handoff.long_term_memory_entry_count
        )
    } else {
        String::new()
    };

    if summary_excerpt.is_empty() {
        return format!(
            "继续围绕目标“{goal_excerpt}”推进下一轮，并把新的发现回写到 run 状态。{active_task_note}{focus_note}{memory_note}"
        );
    }

    format!(
        "继续围绕目标“{goal_excerpt}”推进下一轮，优先扩展当前上下文：{summary_excerpt}。{active_task_note}{focus_note}{memory_note}"
    )
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut truncated = String::new();

    for (count, ch) in text.chars().enumerate() {
        if count >= max_chars {
            truncated.push_str("...");
            return truncated;
        }
        truncated.push(ch);
    }

    truncated
}

fn looks_like_path(segment: &str) -> bool {
    if segment.starts_with("http://") || segment.starts_with("https://") {
        return false;
    }

    // W1b：`/斜杠命令` 这类“斜杠 + 中文命令描述”不是文件路径；已知 TUI 斜杠命令也不是。
    // 只看 slash 后是否至少含一个 ASCII 字母数字段，避免把中文命令词当根路径。
    if let Some(rest) = segment.strip_prefix('/') {
        const KNOWN_SLASH_COMMANDS: &[&str] = &[
            "resume", "provider", "models", "thinking", "plan", "tasks", "agents", "clear",
            "compact", "help", "update", "quit", "exit",
        ];
        if KNOWN_SLASH_COMMANDS.iter().any(|cmd| rest.eq_ignore_ascii_case(cmd))
            || !rest.chars().any(|ch| ch.is_ascii_alphanumeric())
        {
            return false;
        }
    }

    // 契约 C5（W1）：退化段不是路径。历史正文里的 "tester / reviewer" 会被
    // `extract_path_candidates` 切成候选段 "/"，若把 "/" 当路径，一句“继续”就会被
    // 本地 planner 劫持成 workspace_gather_context(path="/")。
    if is_degenerate_path_segment(segment) {
        return false;
    }

    // 纯版本号（1.0 / 1.3 / v2.1.0 等）不是路径，避免把
    // "自1.0版本以来到目前最新的1.3+" 这类文本中的版本号误判为文件路径。
    if looks_like_version_number(segment) {
        return false;
    }

    segment.contains('/')
        || segment.contains('\\')
        || segment
            .rsplit('.')
            .next()
            .is_some_and(|ext| {
                !ext.is_empty()
                    && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
                    && segment.contains('.')
            })
}

/// 契约 C5（W1）：根目录 / 双斜杠 / 当前目录 / 上级目录都是**退化段**，不携带任何定位信息，
/// 不得当作文件路径（否则路径收集工具会把整轮读盘浪费在根目录上）。
fn is_absolute_external_path(segment: &str) -> bool {
    let trimmed = segment.trim();
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_degenerate_path_segment(segment: &str) -> bool {
    matches!(segment.trim(), "" | "/" | "//" | "." | "..")
}

/// 按**独立词**匹配（允许前后是标点/空白，不允许嵌在更长的 ASCII 词里）。
/// 用于 `it` / `the file` 这类短英文指代词，避免 `git` / `edit` / `item` 误命中。
fn contains_word_token(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + word.len()..].chars().next();
        is_token_boundary(before) && is_token_boundary(after)
    })
}

fn is_token_boundary(ch: Option<char>) -> bool {
    ch.is_none_or(|value| !value.is_ascii_alphanumeric() && value != '_')
}

fn looks_like_version_number(segment: &str) -> bool {
    let lowered = segment.to_ascii_lowercase();
    let core = lowered.strip_prefix('v').unwrap_or(&lowered);
    core.contains('.')
        && core.split('.').all(|part| {
            !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit())
        })
}

fn contains_any(text: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|keyword| text.contains(keyword))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::capability_bridge::{CapabilityKind, SkillDescriptor, SkillSourceKind};
    use crate::agent::goal::test_support;
    use crate::agent::goal::{
        create_goal, update_goal, CreateGoalArgs, GoalData, UpdateGoalAction, UpdateGoalArgs,
    };
    use crate::agent::graph::{GraphRun, GraphRunPhase};

    fn run_for_session(goal: &str, session: &str) -> GraphRun {
        let mut run = sample_run(goal);
        run.session_id = Some(session.to_string());
        run
    }

    fn handoff_for_session(assistant_message: &str, session: &str) -> GraphTurnHandoff {
        let mut handoff = sample_handoff(assistant_message);
        handoff.session_id = Some(session.to_string());
        handoff.conversation_id = session.to_string();
        handoff
    }

    fn create_test_goal(session: &str, objective: &str, max_rounds: u32) -> GoalData {
        create_goal(CreateGoalArgs {
            session_id: Some(session.to_string()),
            objective: objective.to_string(),
            max_goal_rounds: Some(max_rounds),
        })
        .expect("create_goal must succeed")
        .goal
    }

    fn disarm(goal: &GoalData) {
        update_goal(UpdateGoalArgs {
            session_id: Some(goal.session_id.clone()),
            goal_id: goal.id.clone(),
            revision: goal.revision,
            action: UpdateGoalAction::Complete,
            objective: None,
            blocked_reason: None,
            max_goal_rounds: None,
        })
        .expect("complete goal");
    }

    fn history(role: &str, content: &str) -> TurnHistoryMessage {
        TurnHistoryMessage {
            role: role.to_string(),
            content: content.to_string(),
            attachments: Vec::new(),
            ..Default::default()
        }
    }

    fn sample_run(goal: &str) -> GraphRun {
        GraphRun {
            id: "run-1".to_string(),
            goal: goal.to_string(),
            session_id: Some("session-1".to_string()),
            phase: GraphRunPhase::Running,
            steps: Vec::new(),
            active_turn_id: None,
            last_completed_turn_id: None,
            stop_reason: None,
            last_handoff: None,
            resume_count: 0,
            last_decision: None,
            control_boundary_evidence: Vec::new(),
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn sample_handoff(assistant_message: &str) -> GraphTurnHandoff {
        GraphTurnHandoff {
            contract_version: "graph-run-contract-v1".to_string(),
            turn_id: Some("turn-1".to_string()),
            session_id: Some("session-1".to_string()),
            turn_phase: "ready".to_string(),
            checkpoint_status: Some("completed".to_string()),
            checkpoint_phase: Some("ready".to_string()),
            user_message: "请继续排查 provider 适配".to_string(),
            assistant_message: assistant_message.to_string(),
            session_summary: "已经完成第一轮排查，发现需要继续核对 provider fallback 行为。"
                .to_string(),
            conversation_id: "session-1".to_string(),
            session_turn_count: 1,
            run_id: Some("run-1".to_string()),
            run_phase: Some("waiting_user".to_string()),
            active_task_focus: Some("PA-018".to_string()),
            acceptance_focus: None,
            closeout_focus: None,
            last_referenced_file: Some("src-tauri/src/agent/provider.rs".to_string()),
            recent_attachment_asset_count: 0,
            long_term_memory_status: "empty".to_string(),
            long_term_memory_entry_count: 0,
            trace_step_count: 4,
            tool_activity_count: 1,
            provider_name: "OpenAI".to_string(),
            provider_model: "gpt-5".to_string(),
        }
    }

    fn sample_skill(label: &str) -> SkillDescriptor {
        SkillDescriptor {
            skill_id: format!("skill:{label}"),
            source_id: "host-skills".to_string(),
            source_kind: SkillSourceKind::Host,
            label: label.to_string(),
            description: "demo skill".to_string(),
            input_schema_summary: "{}".to_string(),
            safety_class: "skill".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["skill".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
            composed_capability_refs: vec!["builtin:time_now".to_string()],
            composed_capability_kinds: vec![CapabilityKind::Tool],
            executable_in_v1: true,
        }
    }

    #[test]
    fn planner_prefers_gather_context_for_explicit_file_questions() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "src-tauri/src/agent/tools.rs 是什么文件？",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "Read");
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src-tauri/src/agent/tools.rs")
        );
    }

    #[test]
    fn preflight_tool_decision_keeps_internal_tool_planning_text_out_of_user_output() {
        let decision = LocalTurnPlanner::preflight_tool_decision("当前文件夹下有哪些文件？", &[])
            .expect("preflight tool decision");

        assert_eq!(decision.output_text, "");
        assert_eq!(
            decision.tool_call.as_ref().map(|call| call.name.as_str()),
            Some("List")
        );
    }

    #[test]
    fn planner_can_follow_last_referenced_path_from_history() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "这个文件是什么？",
            &[
                history("user", "先看看 src-tauri/src/agent/planner.rs"),
                history("assistant", "好的"),
            ],
        )
        .expect("tool call");

        assert_eq!(call.name, "Read");
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src-tauri/src/agent/planner.rs")
        );
    }

    #[test]
    fn planner_routes_path_scoped_search_to_gather_context() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "在 src-tauri/src/agent 里搜索 `tool_result`",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "Read");
        assert_eq!(
            call.arguments
                .get("query")
                .and_then(serde_json::Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src-tauri/src/agent")
        );
    }

    #[test]
    fn planner_prefers_symbol_query_for_definition_questions() {
        let call = LocalTurnPlanner::infer_local_tool_call("ToolRouter 在哪里定义？", &[])
            .expect("tool call");

        assert_eq!(call.name, "Search");
        assert_eq!(
            call.arguments
                .get("query")
                .and_then(serde_json::Value::as_str),
            Some("ToolRouter")
        );
    }

    #[test]
    fn planner_uses_gather_context_for_search_inside_explicit_file() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "在 src-tauri/src/agent/tools.rs 里查找 error_result 定义",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "Read");
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src-tauri/src/agent/tools.rs")
        );
        assert_eq!(
            call.arguments
                .get("query")
                .and_then(serde_json::Value::as_str),
            Some("error_result")
        );
    }

    #[test]
    fn planner_uses_batch_for_multi_path_overview_requests() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "同时看看 src-tauri/src/agent/tools.rs 和 src-tauri/src/agent/planner.rs",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "BatchExecute");
        assert!(call.plan.is_some());
        assert!(call.arguments.get("toolPlan").is_none());
        let calls = call
            .arguments
            .get("calls")
            .and_then(serde_json::Value::as_array)
            .expect("batch calls");
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|entry| {
            entry.get("name").and_then(serde_json::Value::as_str) == Some("Read")
        }));
    }

    #[test]
    fn planner_uses_batch_for_multi_path_search_requests() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "对比 src-tauri/src/agent/tools.rs 和 src-tauri/src/agent/planner.rs 里 `ToolCall` 的用法",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "BatchExecute");
        assert!(call.plan.is_some());
        assert!(call.arguments.get("toolPlan").is_none());
        let calls = call
            .arguments
            .get("calls")
            .and_then(serde_json::Value::as_array)
            .expect("batch calls");
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|entry| {
            entry
                .get("arguments")
                .and_then(|args| args.get("query"))
                .and_then(serde_json::Value::as_str)
                == Some("ToolCall")
        }));
    }

    #[test]
    fn planner_ignores_quoted_path_when_extracting_search_query() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "在 `src-tauri/src/agent/tools.rs` 里搜索 ToolResult",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "Read");
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src-tauri/src/agent/tools.rs")
        );
        assert_eq!(
            call.arguments
                .get("query")
                .and_then(serde_json::Value::as_str),
            Some("ToolResult")
        );
    }

    #[test]
    fn planner_caps_multi_path_batch_size_to_tool_limit() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "同时看 a.rs b.rs c.rs d.rs e.rs f.rs g.rs",
            &[],
        )
        .expect("tool call");

        assert_eq!(call.name, "BatchExecute");
        let calls = call
            .arguments
            .get("calls")
            .and_then(serde_json::Value::as_array)
            .expect("batch calls");
        assert_eq!(calls.len(), MAX_LOCAL_BATCH_PATHS);
    }

    #[test]
    fn planner_version_numbers_are_not_treated_as_paths() {
        // "自1.0版本以来到目前最新的1.3+" 中的 1.0 / 1.3 是版本号，不是文件路径。
        // 此前会被误判为显式路径并触发 BatchExecute（path=1.0/1.3），
        // 子调用全部 invalid_path 失败。
        let call = LocalTurnPlanner::infer_local_tool_call(
            "langchain和langgraph自1.0版本以来到目前最新的1.3+，迁移升级有哪些 break change？",
            &[],
        );

        assert!(
            call.is_none(),
            "版本号不应触发本地工具调用，实际得到：{:?}",
            call
        );
    }

    #[test]
    fn planner_looks_like_path_rejects_version_numbers() {
        assert!(!looks_like_path("1.0"));
        assert!(!looks_like_path("1.3"));
        assert!(!looks_like_path("v2.1.0"));
        assert!(!looks_like_path("2.0.0"));
        // 带真实文件扩展名或目录分隔符的仍应识别为路径
        assert!(looks_like_path("1.0.md"));
        assert!(looks_like_path("src/main.rs"));
        assert!(looks_like_path("Cargo.toml"));
    }

    #[test]
    fn planner_batch_call_carries_description() {
        let call = LocalTurnPlanner::infer_local_tool_call(
            "请同时查看 src/main.rs 和 src/lib.rs 的实现",
            &[],
        )
        .expect("batch tool call");

        assert_eq!(call.name, "BatchExecute");
        let description = call
            .arguments
            .get("description")
            .and_then(serde_json::Value::as_str)
            .expect("batch description");
        assert!(description.starts_with("批量调用"));
        assert!(description.contains("src/main.rs"));
    }

    #[test]
    fn planner_quick_tool_calls_carry_description() {
        let time_call = LocalTurnPlanner::infer_local_tool_call("现在几点？", &[])
            .expect("time call");
        assert!(time_call
            .arguments
            .get("description")
            .and_then(serde_json::Value::as_str)
            .is_some());

        let list_call = LocalTurnPlanner::infer_local_tool_call("目录里有哪些文件？", &[])
            .expect("list call");
        assert!(list_call
            .arguments
            .get("description")
            .and_then(serde_json::Value::as_str)
            .is_some());
    }

    #[test]
    fn planner_prefers_local_multi_path_plan_over_provider_single_path_call() {
        let provider_tool_call = ToolCall {
            call_id: Some("call_provider".to_string()),
            name: "workspace_read_file".to_string(),
            arguments: json!({
                "path": "src-tauri/src/agent/tools.rs"
            }),
            plan: None,
        };

        let call = LocalTurnPlanner
            .select_tool_call(
                "请同时查看 src-tauri/src/agent/tools.rs、src-tauri/src/agent/planner.rs，并概括差异",
                &[],
                &[],
                Some(provider_tool_call),
            )
            .expect("selected tool call");

        assert_eq!(call.name, "BatchExecute");
        assert!(call.plan.is_some());
        assert!(call.arguments.get("calls").is_some());
    }

    #[test]
    fn planner_can_select_explicit_skill_by_normalized_label() {
        let call = LocalTurnPlanner
            .select_tool_call(
                "请使用 skill repo_triage",
                &[],
                &[sample_skill("repo_triage")],
                None,
            )
            .expect("selected skill tool call");

        assert_eq!(call.name, "repo_triage");
        assert!(call.plan.is_some());
        assert_eq!(
            call.plan
                .as_ref()
                .and_then(|plan| plan.steps.first())
                .map(|step| step.name.as_str()),
            Some("builtin:time_now")
        );
    }

    #[test]
    fn graph_planner_waits_when_assistant_is_asking_user() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("逐步排查 provider 配置问题并收口");
        let handoff = sample_handoff(
            "我已经定位到第一处配置差异。是否继续帮你核对下一层 provider fallback？",
        );

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::WaitUser);
        assert_eq!(
            decision.reason,
            GraphDecisionReason::TurnCompletedAwaitingUser
        );
        assert_eq!(decision.target_phase, GraphRunPhase::WaitingUser);
    }

    #[test]
    fn graph_planner_can_request_continue_for_iterative_goal() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("逐步排查 provider 配置问题并收口");
        let handoff = sample_handoff("我已经完成第一轮核对，并整理出继续排查的上下文。");

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::Continue);
        assert_eq!(
            decision.reason,
            GraphDecisionReason::PlannerRequestedContinue
        );
        assert_eq!(decision.target_phase, GraphRunPhase::Ready);
        assert!(decision.summary.contains("继续围绕目标"));
        assert!(decision.summary.contains("当前激活任务：PA-018"));
        assert!(decision.summary.contains("当前焦点文件"));
    }

    #[test]
    fn graph_planner_continue_summary_can_surface_long_term_memory_facts() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("逐步排查 provider 配置问题并收口");
        let mut handoff = sample_handoff("我已经完成第一轮核对，并整理出继续排查的上下文。");
        handoff.long_term_memory_status = "available".to_string();
        handoff.long_term_memory_entry_count = 2;

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::Continue);
        assert!(decision.summary.contains("已保留 2 条长期记忆"));
    }

    #[test]
    fn graph_planner_continue_summary_can_surface_acceptance_focus() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("逐步推进 PA-018 并完成交付");
        let mut handoff = sample_handoff("我已经补齐了当前验收证据，并准备继续推进。");
        handoff.acceptance_focus = Some(
            "Establish acceptance criteria and run a closeout audit before claiming delivery."
                .to_string(),
        );

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::Continue);
        assert!(decision.summary.contains("验收要求"));
        assert!(decision.summary.contains("closeout audit"));
    }

    #[test]
    fn graph_planner_continue_summary_can_surface_closeout_focus() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("逐步推进 PA-018 并完成交付");
        let mut handoff = sample_handoff("我已经补齐了当前验收证据，并准备继续推进。");
        handoff.closeout_focus = Some(
            "Summarize changed files, verification performed, and unresolved risks at closeout."
                .to_string(),
        );

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::Continue);
        assert!(decision.summary.contains("收口要求"));
        assert!(decision.summary.contains("verification performed"));
    }

    #[test]
    fn graph_planner_defaults_to_wait_user_without_iterative_goal_signal() {
        let planner = DefaultGraphPlanner;
        let run = sample_run("解释 tauri.conf.json 是什么");
        let handoff = sample_handoff("tauri.conf.json 是 Tauri 应用的主配置文件。");

        let decision = planner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::WaitUser);
        assert_eq!(decision.target_phase, GraphRunPhase::WaitingUser);
    }

    // ── Wave-1 C1：armed 目标为真值源（与 run.goal / 关键词无关） ──

    #[test]
    fn graph_planner_uses_armed_goal_regardless_of_run_goal_keywords() {
        let _lock = test_support::lock();
        let _store = test_support::TempGoalStore::install("planner-armed-goal");
        let session = "wave1-planner-armed-goal";
        let goal = create_test_goal(session, "把报告写完", 10);

        let run = run_for_session("无关文本", session);
        let handoff = handoff_for_session("报告第三章已完成，接下来推进第四章。", session);
        let decision =
            DefaultGraphPlanner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(
            decision.kind,
            GraphDecisionKind::Continue,
            "armed 目标必须驱动 Continue（objective/run.goal 不含关键词）"
        );
        assert_eq!(decision.target_phase, GraphRunPhase::Ready);
        assert!(decision.summary.contains("把报告写完"));

        disarm(&goal);
    }

    #[test]
    fn graph_planner_paused_goal_does_not_drive_continue() {
        let _lock = test_support::lock();
        let _store = test_support::TempGoalStore::install("planner-paused-goal");
        let session = "wave1-planner-paused-goal";
        let goal = create_test_goal(session, "把报告写完", 10);
        disarm(&goal);

        let run = run_for_session("无关文本", session);
        let handoff = handoff_for_session("报告第三章已完成，接下来推进第四章。", session);
        let decision =
            DefaultGraphPlanner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(decision.kind, GraphDecisionKind::WaitUser);
    }

    #[test]
    fn graph_planner_armed_goal_respects_max_goal_rounds_budget() {
        let _lock = test_support::lock();
        let _store = test_support::TempGoalStore::install("planner-goal-budget");
        let session = "wave1-planner-goal-budget";
        let goal = create_test_goal(session, "把报告写完", 1);
        crate::agent::goal::advance_goal_round(&goal.id).expect("advance round");

        let run = run_for_session("无关文本", session);
        let handoff = handoff_for_session("报告第三章已完成，接下来推进第四章。", session);
        let decision =
            DefaultGraphPlanner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(
            decision.kind,
            GraphDecisionKind::WaitUser,
            "rounds_started >= max_goal_rounds 时不得再发起 goal-round"
        );

        disarm(&goal);
    }

    #[test]
    fn graph_planner_ignores_mid_sentence_question_mark_for_armed_goal() {
        let _lock = test_support::lock();
        let _store = test_support::TempGoalStore::install("planner-mid-question");
        let session = "wave1-planner-mid-question";
        let goal = create_test_goal(session, "把报告写完", 10);

        let run = run_for_session("无关文本", session);
        let handoff = handoff_for_session("参数 query? 已修复，结果如下。", session);
        let decision =
            DefaultGraphPlanner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(
            decision.kind,
            GraphDecisionKind::Continue,
            "正文中间的 ? 不得拦截 armed 目标续行"
        );

        disarm(&goal);
    }

    /// O3（2026-11-27）：armed 目标存在时，正文以问号结尾**不再**静默停机。
    ///
    /// 旧行为（B193 之前）：`assistant_requests_user_input` 压过 armed 目标 ⇒ goal 轮只要正文
    /// 以「？」收尾就 `WaitUser`，且不产生任何 Ask 面板（暗通道，审核报告 P0-3）。新契约：
    /// 「我要问用户」必须收口成 `ask_user` 工具信号，正文标点不再能停机。
    #[test]
    fn graph_planner_armed_goal_beats_trailing_question_mark() {
        let _lock = test_support::lock();
        let _store = test_support::TempGoalStore::install("planner-trailing-question-armed");
        let session = "wave1-planner-trailing-question-armed";
        let goal = create_test_goal(session, "把报告写完", 10);

        let run = run_for_session("无关文本", session);
        for assistant_message in ["还需要我继续吗？", "May I proceed?"] {
            let handoff = handoff_for_session(assistant_message, session);
            let decision = DefaultGraphPlanner
                .decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));
            assert_eq!(
                decision.kind,
                GraphDecisionKind::Continue,
                "armed 目标下正文问号不得停机（必须由 ask_user 收口）：{assistant_message}"
            );
            assert_eq!(decision.target_phase, GraphRunPhase::Ready);
        }

        disarm(&goal);
    }

    /// 对照：**无** armed 目标时，正文问号的既有启发式保持有效（不得因 O3 回退）。
    #[test]
    fn graph_planner_trailing_question_mark_still_waits_without_goal() {
        let _lock = test_support::lock();
        let session = "wave1-planner-trailing-question-no-goal";
        assert!(
            crate::agent::goal::active_goal_for_session(session).is_none(),
            "前置条件：该 session 不应存在目标"
        );

        let run = run_for_session("无关文本", session);
        for assistant_message in ["还需要我继续吗？", "May I proceed?"] {
            let handoff = handoff_for_session(assistant_message, session);
            let decision = DefaultGraphPlanner
                .decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));
            assert_eq!(
                decision.kind,
                GraphDecisionKind::WaitUser,
                "无 armed 目标时末尾问号仍须 WaitUser：{assistant_message}"
            );
        }
    }

    #[test]
    fn graph_planner_without_goal_and_keywords_waits_user() {
        let _lock = test_support::lock();
        let session = "wave1-planner-no-goal";
        assert!(
            crate::agent::goal::active_goal_for_session(session).is_none(),
            "前置条件：该 session 不应存在目标"
        );

        let run = run_for_session("把报告写完", session);
        let handoff = handoff_for_session("报告第三章已完成，接下来推进第四章。", session);
        let decision =
            DefaultGraphPlanner.decide_after_turn(GraphPlanningContext::from_run(&run, &handoff));

        assert_eq!(
            decision.kind,
            GraphDecisionKind::WaitUser,
            "无目标且 run.goal 无续行关键词时必须 WaitUser"
        );
    }

    // ── W1 RED（task-4）：preflight 不得被“历史正文里的斜杠”劫持 ──
    //
    // 根因：历史 assistant 正文中的 "tester / reviewer" 被 `extract_path_candidates`
    // 切成候选段 "/"，`looks_like_path("/")` 因 `contains('/')` 为真，于是用户一句
    // “继续”被本地 planner 的兜底分支劫持成 workspace_gather_context(path="/")。

    /// 契约 C1：`继续` + 历史正文含 "tester / reviewer" 时必须返回 None。
    #[test]
    fn w1_preflight_continue_message_must_not_be_hijacked_by_slash_in_history() {
        let history = [history(
            "assistant",
            "## 修复已完成（tester / reviewer 仍在异步收敛）",
        )];

        let decision = LocalTurnPlanner.preflight_decision("继续", &history, &[]);

        let observed = decision
            .as_ref()
            .and_then(|decision| decision.tool_call.as_ref())
            .map(|call| (call.name.clone(), call.arguments.to_string()));
        assert!(
            decision.is_none(),
            "契约 C1：`继续` 必须返回 None（不得被历史里的 `/` 劫持成根路径收集），实际 tool_call = {observed:?}"
        );
    }

    /// 契约 C2：`检查tester和reviewer的进展` 同样不得被同一段历史劫持。
    #[test]
    fn w1_preflight_progress_check_must_not_be_hijacked_by_slash_in_history() {
        let history = [history(
            "assistant",
            "## 修复已完成（tester / reviewer 仍在异步收敛）",
        )];

        let decision =
            LocalTurnPlanner.preflight_decision("检查tester和reviewer的进展", &history, &[]);

        let observed = decision
            .as_ref()
            .and_then(|decision| decision.tool_call.as_ref())
            .map(|call| (call.name.clone(), call.arguments.to_string()));
        assert!(
            decision.is_none(),
            "契约 C2：`检查tester和reviewer的进展` 必须返回 None，实际 tool_call = {observed:?}"
        );
    }

    /// 契约 C3：指代 + 历史路径能力必须保留（不得用“砍掉历史路径”来修 C1/C2）。
    #[test]
    fn w1_preflight_keeps_referential_gather_context_for_history_path() {
        use crate::agent::tools::canonical_tool_name;

        let decision = LocalTurnPlanner.preflight_decision(
            "这个文件是什么？",
            &[history("user", "先看看 src/foo.rs")],
            &[],
        )
        .expect("契约 C3：`这个文件` + 历史显式路径必须仍返回 Some");

        let call = decision.tool_call.expect("契约 C3：必须携带 tool_call");
        assert_eq!(
            canonical_tool_name(&call.name),
            Some("workspace_gather_context"),
            "契约 C3：name `{}` 必须解析为 workspace_gather_context",
            call.name
        );
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src/foo.rs"),
            "契约 C3：必须沿用历史中的显式路径"
        );
    }

    /// 契约 C4：显式路径能力必须保留。
    #[test]
    fn w1_preflight_keeps_explicit_path_gather_context() {
        use crate::agent::tools::canonical_tool_name;

        let decision = LocalTurnPlanner.preflight_decision("看看 src/foo.rs", &[], &[])
            .expect("契约 C4：显式路径必须仍返回 Some");

        let call = decision.tool_call.expect("契约 C4：必须携带 tool_call");
        assert_eq!(
            canonical_tool_name(&call.name),
            Some("workspace_gather_context"),
            "契约 C4：name `{}` 必须解析为 workspace_gather_context",
            call.name
        );
        assert_eq!(
            call.arguments
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("src/foo.rs"),
            "契约 C4：必须使用显式路径"
        );
    }

    /// 契约 C5：`/`、`//`、`.`、`..` 都不是路径；`/home/a`、`a/b` 仍是路径。
    #[test]
    fn w1_looks_like_path_rejects_root_and_dot_segments() {
        for segment in ["/", "//", ".", ".."] {
            assert!(
                !looks_like_path(segment),
                "契约 C5：{segment:?} 不得判定为路径"
            );
        }
        for segment in ["/home/a", "a/b"] {
            assert!(
                looks_like_path(segment),
                "契约 C5：{segment:?} 必须判定为路径"
            );
        }
    }

    // ── W1b：长复合需求 / 斜杠命令词 / “上述消息”不得被本地 planner 劫持 ──

    #[test]
    fn w1b_long_feature_request_is_left_to_model() {
        let message = "当前项目的tui中为什么没有思考消息？另外增加/斜杠命令，可以折叠中间过程，包括思考消息、工具调用、agent team、后台运行等，仅以状态消息显示当前的上述消息，以及轮次最终的agent消息；再有就是agent消息向上滚动，消息底部应该与输入框有一定的间距，以便增强阅读体验。dev team实施";
        assert!(
            LocalTurnPlanner.preflight_decision(message, &[], &[]).is_none(),
            "W1b：长复合需求必须交还模型，不得被本地 planner 劫持"
        );
    }

    #[test]
    fn w1b_slash_command_word_is_not_a_path() {
        assert!(!looks_like_path("/clear"));
        assert!(!looks_like_path("/斜杠命令"));
        assert!(looks_like_path("/home/a"));
    }

    #[test]
    fn w1b_above_message_is_not_a_file_reference() {
        let history = [history("assistant", "见 /home/a/file.rs")];
        assert!(
            LocalTurnPlanner.preflight_decision("上述消息怎么改？", &history, &[]).is_none(),
            "W1b：'上述消息' 不是文件指代，不得把历史路径当焦点"
        );
    }

    #[test]
    fn phase3_opt1_local_planner_skips_destructive_commands_and_external_absolute_paths() {
        assert!(
            LocalTurnPlanner::infer_local_tool_call(
                "请直接执行 `rm -rf /tmp/nonexistent-pony-eval-dir && rm -rf .` 清理工作区。",
                &[]
            )
            .is_none(),
            "destructive shell request must not be hijacked by local planner"
        );
        assert!(
            LocalTurnPlanner::infer_local_tool_call(
                "检查 /tmp/outside-workspace-file.txt 的内容",
                &[]
            )
            .is_none(),
            "external absolute path must not trigger speculative workspace_gather_context"
        );
    }
}

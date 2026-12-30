//! RFC §14.3 执行计划报告：只读解释真实安装路径使用的规则运行时、观察顺序、
//! 独立/融合求值批次、提交合并、串行屏障与规则间依赖。
//!
//! 本模块直接复用安装阶段使用的 [`build_rule_runtimes`]、[`phase_rule_indices`]、
//! [`super::fusion::plan_batches`] 与真实求值路径记录，不维护第二套调度器，
//! 也不安装 `World` 或推进固定步。默认策略与候选策略分别标注，候选仅报告不切换默认。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};

use super::fusion::{fusion_blocker, plan_batches, EvalBatch, FusionPolicy};
use super::{build_rule_runtimes, phase_rule_indices, RuntimeSet};
use crate::definition::rules::HostRequestArgument;
use crate::definition::{
    ActionPlan, CompiledSimulation, ConditionPlan, RulePhase, RulePlan, TriggerPlan, ValueExpr,
};
use crate::simulation::eval::precompiled::EvalPolicy;

/// 执行计划报告结构版本。
pub const EXECUTION_PLAN_SCHEMA_VERSION: u32 = 1;
/// 依赖图条目上限；达到上限后停止枚举并在报告中标记不完整。
pub const MAX_EXECUTION_PLAN_DEPENDENCIES: usize = 8_192;

/// 执行计划所用的安装期策略：求值候选与融合候选分别记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionPlanPolicy {
    pub eval: EvalPolicy,
    pub fusion: FusionPolicy,
}

impl ExecutionPlanPolicy {
    /// 安装默认策略（宿主后端或 Cranelift、每规则独立系统）。
    pub const DEFAULT: Self = Self {
        eval: EvalPolicy::AUTO,
        fusion: FusionPolicy::REFERENCE,
    };
    /// 显式候选策略（预编译求值 + 融合二元组，仅用于报告或显式安装）。
    pub const CANDIDATE: Self = Self {
        eval: EvalPolicy::PRECOMPILED_STEP_TOWARD,
        fusion: FusionPolicy::FUSED,
    };

    /// 该策略是否为安装默认参考路径。
    #[must_use]
    pub const fn is_default(self) -> bool {
        self.eval.automatic() && !self.fusion.enabled()
    }

    /// 默认与候选的明确标签。
    #[must_use]
    pub const fn variant(self) -> ExecutionPlanVariant {
        if self.is_default() {
            ExecutionPlanVariant::Default
        } else {
            ExecutionPlanVariant::Candidate
        }
    }
}

impl Default for ExecutionPlanPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// 报告对应默认参考路径还是候选策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPlanVariant {
    Default,
    Candidate,
}

impl ExecutionPlanVariant {
    /// 稳定可读标签。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "default(宿主后端或 Cranelift JIT)",
            Self::Candidate => "candidate(候选，仅报告未切换默认)",
        }
    }
}

/// 规则触发的宿主请求动作计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleHostRequestPlan {
    pub action_index: usize,
    pub op: String,
    pub version: u32,
    pub rule_id: String,
    pub phase: RulePhase,
    pub argument: HostRequestArgument,
}

/// 完整规则读写集；读取集合包含 `core:step_toward_i32` 对写入字段的隐式观察读取。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleAccessSet {
    pub query_components: Vec<String>,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
    pub host_requests: Vec<RuleHostRequestPlan>,
}

/// 从真实编译规则计划收集完整读写集与宿主请求。
///
/// `core:step_toward_i32` 求值读取写入字段旧值，因此写入字段同时进入 `reads`；
/// 写入命令只在提交阶段生效。
#[must_use]
pub fn collect_rule_access_set(plan: &RulePlan) -> RuleAccessSet {
    let query_components = plan
        .query
        .all
        .iter()
        .map(|component| component.id.clone())
        .collect();
    let mut reads = BTreeSet::new();
    let mut writes = BTreeSet::new();
    let mut host_requests = Vec::new();
    for condition in &plan.when {
        match condition {
            ConditionPlan::Eq { left, right }
            | ConditionPlan::Lt { left, right }
            | ConditionPlan::Lte { left, right } => {
                collect_expr_reads(left, &mut reads);
                collect_expr_reads(right, &mut reads);
            }
        }
    }
    for (action_index, action) in plan.actions.iter().enumerate() {
        match action {
            ActionPlan::StepTowardI32 {
                write,
                target,
                step,
            } => {
                let field = field_address(write);
                writes.insert(field.clone());
                // 求值读取旧值；RuleReadQuery 与参考求值器都把它纳入读取集合。
                reads.insert(field);
                collect_expr_reads(target, &mut reads);
                collect_expr_reads(step, &mut reads);
            }
            ActionPlan::HostRequest {
                op,
                version,
                rule_id,
                phase,
                argument,
            } => host_requests.push(RuleHostRequestPlan {
                action_index,
                op: op.clone(),
                version: *version,
                rule_id: rule_id.clone(),
                phase: *phase,
                argument: *argument,
            }),
        }
    }
    RuleAccessSet {
        query_components,
        reads: reads.into_iter().collect(),
        writes: writes.into_iter().collect(),
        host_requests,
    }
}

fn field_address(address: &crate::definition::FieldAddress) -> String {
    format!("{}.{}", address.component, address.field)
}

fn collect_expr_reads(expression: &ValueExpr, reads: &mut BTreeSet<String>) {
    if let ValueExpr::Field(field) = expression {
        reads.insert(field_address(field));
    }
}

/// 阶段内观察系统（每条规则按真实安装的 `RuleObserveSet(index)` 串行链接）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationSystemPlan {
    pub rule_id: String,
    pub rule_index: usize,
    pub system: &'static str,
    pub rule_set: String,
    pub set: RuntimeSet,
    pub serial_order: usize,
    pub query_components: Vec<String>,
}

/// 求值系统形态：独立单规则或融合固定二元组。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvaluationKind {
    Independent,
    FusedPair,
}

impl EvaluationKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Independent => "independent(独立)",
            Self::FusedPair => "fused_pair(融合二元组)",
        }
    }
}

/// 单个真实求值系统（由安装期 `install_single`/`install_pair` 生成）的计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluationSystemPlan {
    pub kind: EvaluationKind,
    pub rules: Vec<String>,
    pub rule_indices: Vec<usize>,
    pub system: &'static str,
    pub set: RuntimeSet,
    pub decision: String,
}

/// 阶段提交系统；单一系统按规则优先级/ID/主体稳定 ID 合并并拒绝同键重复写。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSystemPlan {
    pub system: &'static str,
    pub set: RuntimeSet,
    pub serial: bool,
    pub merged_rules: Vec<String>,
    pub write_order: Vec<&'static str>,
    pub duplicate_write_check: &'static str,
}

/// 单条规则在真实执行路径中的系统与求值路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleExecutionPlan {
    pub rule_id: String,
    pub rule_index: usize,
    pub phase: RulePhase,
    pub priority: i16,
    pub trigger: TriggerPlan,
    pub query_components: Vec<String>,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
    pub host_requests: Vec<RuleHostRequestPlan>,
    pub observe_system: String,
    pub evaluation_system: String,
    pub evaluation_kind: EvaluationKind,
    pub fused_partner: Option<String>,
    pub evaluation_path: EvaluationPath,
    pub evaluation_path_note: String,
}

/// 求值器路径：参考解释求值或预编译模板候选。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvaluationPath {
    Backend,
    Reference,
    PrecompiledCandidate,
}

impl EvaluationPath {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Backend => "backend(安装时编译，无隐式回退)",
            Self::Reference => "reference(参考求值器 evaluate_active)",
            Self::PrecompiledCandidate => "candidate(预编译固定槽位 + step_toward_i32 模板)",
        }
    }
}

/// 单个逻辑阶段的真实系统计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseExecutionPlan {
    pub phase: RulePhase,
    pub ordered_sets: Vec<RuntimeSet>,
    pub observation_systems: Vec<ObservationSystemPlan>,
    pub evaluation_systems: Vec<EvaluationSystemPlan>,
    pub commit_system: CommitSystemPlan,
    pub rules: Vec<RuleExecutionPlan>,
}

/// 串行屏障类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SerialBarrierKind {
    ObserveSetup,
    IdentityValidation,
    ObserveRuleOrder,
    ObserveFinish,
    ObserveToEvaluate,
    EvaluateToCommit,
    CommitMerge,
    CrossPhase,
}

impl SerialBarrierKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ObserveSetup => "observe_setup",
            Self::IdentityValidation => "identity_validation",
            Self::ObserveRuleOrder => "observe_rule_order",
            Self::ObserveFinish => "observe_finish",
            Self::ObserveToEvaluate => "observe_to_evaluate",
            Self::EvaluateToCommit => "evaluate_to_commit",
            Self::CommitMerge => "commit_merge",
            Self::CrossPhase => "cross_phase",
        }
    }
}

/// 真实安装配置中的串行屏障（不是估算的第二套调度）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialBarrier {
    pub kind: SerialBarrierKind,
    /// `None` 表示跨阶段屏障。
    pub phase: Option<RulePhase>,
    pub before: String,
    pub after: String,
    pub reason: &'static str,
}

/// 规则间依赖类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DependencyKind {
    SamePhaseReadWrite,
    SamePhaseWriteWrite,
    CrossPhaseCommitOrder,
}

impl DependencyKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SamePhaseReadWrite => "same_phase_read_write",
            Self::SamePhaseWriteWrite => "same_phase_write_write",
            Self::CrossPhaseCommitOrder => "cross_phase_commit_order",
        }
    }
}

/// 规则间字段依赖/冲突边。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleDependency {
    pub kind: DependencyKind,
    pub from_rule: String,
    pub to_rule: String,
    pub field: String,
    pub detail: &'static str,
}

/// 执行计划与参考布局分析（`layout_report`）的关系。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutAnalysisRelation {
    pub reference_layout: &'static str,
    pub runtime_layout_changed: bool,
    pub layout_report_execution_mode: &'static str,
    pub identity_bytes: usize,
    pub explanation: &'static str,
}

/// 确定性、可读的 RFC §14.3 执行计划报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionPlanReport {
    pub schema_version: u32,
    pub variant: ExecutionPlanVariant,
    pub policy: ExecutionPlanPolicy,
    pub identity_bytes: usize,
    pub phases: Vec<PhaseExecutionPlan>,
    pub serial_barriers: Vec<SerialBarrier>,
    /// 依赖条目上限；超限时只保留上限内的确定性前缀。
    pub dependency_limit: usize,
    /// 依赖枚举是否达到上限而提前停止；`true` 表示依赖图不完整。
    pub dependencies_truncated: bool,
    pub dependencies: Vec<RuleDependency>,
    pub layout_relation: LayoutAnalysisRelation,
}

impl ExecutionPlanReport {
    /// 按真实安装路径规划逻辑构造报告；只读，不安装或运行 `World`。
    #[must_use]
    pub fn build(simulation: &CompiledSimulation, policy: ExecutionPlanPolicy) -> Self {
        build_execution_plan_report(simulation, policy)
    }

    /// 阶段计划查询。
    #[must_use]
    pub fn phase(&self, phase: RulePhase) -> Option<&PhaseExecutionPlan> {
        self.phases.iter().find(|item| item.phase == phase)
    }

    /// 依赖图是否完整（未因条目上限截断）。
    #[must_use]
    pub const fn dependencies_complete(&self) -> bool {
        !self.dependencies_truncated
    }

    /// 规则计划查询。
    #[must_use]
    pub fn rule(&self, rule_id: &str) -> Option<&RuleExecutionPlan> {
        self.phases
            .iter()
            .flat_map(|phase| phase.rules.iter())
            .find(|rule| rule.rule_id == rule_id)
    }

    /// 渲染确定性文本报告。
    #[must_use]
    pub fn render(&self) -> String {
        render_execution_plan_report(self)
    }
}

impl fmt::Display for ExecutionPlanReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// 构造默认参考路径的执行计划报告。
#[must_use]
pub fn build_default_execution_plan_report(simulation: &CompiledSimulation) -> ExecutionPlanReport {
    build_execution_plan_report(simulation, ExecutionPlanPolicy::DEFAULT)
}

/// 构造显式候选策略的执行计划报告（仅报告，不切换安装默认）。
#[must_use]
pub fn build_candidate_execution_plan_report(
    simulation: &CompiledSimulation,
) -> ExecutionPlanReport {
    build_execution_plan_report(simulation, ExecutionPlanPolicy::CANDIDATE)
}

/// 按给定策略构造执行计划报告；直接复用真实规则运行时构造与批次规划函数。
#[must_use]
pub fn build_execution_plan_report(
    simulation: &CompiledSimulation,
    policy: ExecutionPlanPolicy,
) -> ExecutionPlanReport {
    let rules = build_rule_runtimes(simulation, policy.eval);
    let access_sets: Vec<RuleAccessSet> = rules
        .iter()
        .map(|rule| collect_rule_access_set(&rule.plan))
        .collect();
    let simulate_indices = phase_rule_indices(&rules, RulePhase::EngineSimulate);
    let reaction_indices = phase_rule_indices(&rules, RulePhase::EngineReaction);

    let mut phases = Vec::with_capacity(2);
    let mut serial_barriers = Vec::new();
    for (phase, indices) in [
        (RulePhase::EngineSimulate, &simulate_indices),
        (RulePhase::EngineReaction, &reaction_indices),
    ] {
        let phase_plan = build_phase_plan(
            phase,
            indices,
            &rules,
            &access_sets,
            policy,
            &mut serial_barriers,
        );
        phases.push(phase_plan);
    }
    serial_barriers.push(SerialBarrier {
        kind: SerialBarrierKind::CrossPhase,
        phase: None,
        before: "EngineSet::Decision（含 SimulateObserve/Evaluate/Commit）".to_string(),
        after: "EngineSet::Reaction（含 ReactionObserve/Evaluate/Commit）".to_string(),
        reason: "EngineSet 链 Decision -> Motion -> Combat -> Reaction：simulate 提交先于 reaction 观察，宿主 Combat/Reaction 位于两者之间",
    });

    let (dependencies, dependencies_truncated) = collect_dependencies(
        &simulate_indices,
        &reaction_indices,
        &rules,
        &access_sets,
        MAX_EXECUTION_PLAN_DEPENDENCIES,
    );
    let identity_bytes = simulation.simulation_identity_bytes().len();
    ExecutionPlanReport {
        schema_version: EXECUTION_PLAN_SCHEMA_VERSION,
        variant: policy.variant(),
        policy,
        identity_bytes,
        phases,
        serial_barriers,
        dependency_limit: MAX_EXECUTION_PLAN_DEPENDENCIES,
        dependencies_truncated,
        dependencies,
        layout_relation: LayoutAnalysisRelation {
            reference_layout: "layout_report reference：每个动态逻辑组件保留一个物理动态组件，字段按 FieldId 升序、对齐 1",
            runtime_layout_changed: false,
            layout_report_execution_mode: "reference",
            identity_bytes,
            explanation: "执行计划报告与参考布局分析读取同一冻结定义与规则读写集合（含 step_toward_i32 写字段隐式读取）；布局报告仅分析字段布局候选且不应用，本报告描述实际安装系统与依赖，不改变布局、候选策略或权威身份",
        },
    }
}

fn build_phase_plan(
    phase: RulePhase,
    indices: &[usize],
    rules: &[super::RuleRuntime],
    access_sets: &[RuleAccessSet],
    policy: ExecutionPlanPolicy,
    barriers: &mut Vec<SerialBarrier>,
) -> PhaseExecutionPlan {
    let (observe_set, evaluate_set, commit_set, prefix) = match phase {
        RulePhase::EngineSimulate => (
            RuntimeSet::SimulateObserve,
            RuntimeSet::SimulateEvaluate,
            RuntimeSet::SimulateCommit,
            "simulate",
        ),
        RulePhase::EngineReaction => (
            RuntimeSet::ReactionObserve,
            RuntimeSet::ReactionEvaluate,
            RuntimeSet::ReactionCommit,
            "reaction",
        ),
    };
    let direct = super::direct::eligible(indices, rules, policy.fusion);
    let observation_systems: Vec<ObservationSystemPlan> = indices
        .iter()
        .enumerate()
        .map(|(serial_order, &rule_index)| ObservationSystemPlan {
            rule_id: rules[rule_index].id.clone(),
            rule_index,
            system: if direct {
                "reserve_query_budget（追踪时保留输入）"
            } else {
                "observe_rule"
            },
            rule_set: format!("RuleObserveSet({rule_index})"),
            set: observe_set,
            serial_order,
            query_components: access_sets[rule_index].query_components.clone(),
        })
        .collect();

    let batches = plan_batches(phase, indices, rules, policy.fusion);
    let mut evaluation_systems = Vec::with_capacity(batches.len());
    let mut rule_eval: Vec<Option<(String, EvaluationKind, Option<String>)>> =
        vec![None; rules.len()];
    let mut cursor = 0usize;
    for (batch_index, batch) in batches.iter().enumerate() {
        match *batch {
            EvalBatch::Single(rule_index) => {
                let rule = &rules[rule_index];
                let decision = if !policy.fusion.enabled() {
                    "默认参考策略：融合候选关闭，每规则独立系统".to_string()
                } else if let Some(next_index) = indices.get(cursor + 1) {
                    match fusion_blocker(phase, rule, &rules[*next_index]) {
                        Some(blocker) => format!(
                            "候选融合未配对：与下一条规则 {} 不兼容（{}），保持独立系统",
                            rules[*next_index].id,
                            blocker.label()
                        ),
                        None => {
                            "候选融合未配对：沿用实际 plan_batches 结果保持独立系统".to_string()
                        }
                    }
                } else {
                    "候选融合未配对：阶段内无下一条规则".to_string()
                };
                let system = format!("evaluate_single[{}]({})", batch_index, rule.id);
                evaluation_systems.push(EvaluationSystemPlan {
                    kind: EvaluationKind::Independent,
                    rules: vec![rule.id.clone()],
                    rule_indices: vec![rule_index],
                    system: if direct {
                        "direct_query（密集动态查询按表连续读取；稀疏过滤与原生字段逐行读取）"
                    } else {
                        "evaluate_rule_at（独立单规则系统）"
                    },
                    set: evaluate_set,
                    decision,
                });
                rule_eval[rule_index] = Some((system, EvaluationKind::Independent, None));
                cursor += 1;
            }
            EvalBatch::Pair(first, second) => {
                let first_rule = &rules[first];
                let second_rule = &rules[second];
                let system = format!(
                    "evaluate_pair[{}]({}, {})",
                    batch_index, first_rule.id, second_rule.id
                );
                let decision = "候选融合配对：同阶段、同触发计划且查询必需组件与完整读集合（含 step_toward_i32 写字段隐式读取）一致；批内依次调用 evaluate_rule_at 并分别发布槽位".to_string();
                evaluation_systems.push(EvaluationSystemPlan {
                    kind: EvaluationKind::FusedPair,
                    rules: vec![first_rule.id.clone(), second_rule.id.clone()],
                    rule_indices: vec![first, second],
                    system: "evaluate_rule_at（融合二元组系统）",
                    set: evaluate_set,
                    decision,
                });
                rule_eval[first] = Some((
                    system.clone(),
                    EvaluationKind::FusedPair,
                    Some(second_rule.id.clone()),
                ));
                rule_eval[second] = Some((
                    system,
                    EvaluationKind::FusedPair,
                    Some(first_rule.id.clone()),
                ));
                cursor += 2;
            }
        }
    }

    let mut merged_rules: Vec<&super::RuleRuntime> =
        indices.iter().map(|&index| &rules[index]).collect();
    merged_rules.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
    let commit_system = CommitSystemPlan {
        system: match phase {
            RulePhase::EngineSimulate => "simulate_commit",
            RulePhase::EngineReaction => "reaction_commit",
        },
        set: commit_set,
        serial: true,
        merged_rules: merged_rules.iter().map(|rule| rule.id.clone()).collect(),
        write_order: vec!["priority_desc", "rule_id_asc", "stable_id_asc"],
        duplicate_write_check: "validate_writes 按 (stable_id, component_id, field_id) 拒绝重复写，不依赖求值系统调度顺序",
    };

    let rule_plans: Vec<RuleExecutionPlan> = indices
        .iter()
        .map(|&rule_index| {
            let rule = &rules[rule_index];
            let access = &access_sets[rule_index];
            let (evaluation_system, evaluation_kind, fused_partner) =
                rule_eval[rule_index].clone().unwrap_or_else(|| {
                    (
                        format!("missing({})", rule.id),
                        EvaluationKind::Independent,
                        None,
                    )
                });
            let (evaluation_path, evaluation_path_note) = if policy.eval.automatic() {
                (
                    EvaluationPath::Backend,
                    "默认 Cranelift JIT；宿主可显式注册 RuleBackendProvider，缺少后端时拒绝安装"
                        .into(),
                )
            } else if rule.precompiled.is_some() {
                (
                    EvaluationPath::PrecompiledCandidate,
                    "候选：预编译固定字段槽位 + 通用 step_toward_i32 模板（安装期冻结）"
                        .to_string(),
                )
            } else if policy.eval.enabled() {
                (
                    EvaluationPath::Reference,
                    "候选已请求但规则形态不支持预编译，回退参考求值器 evaluate_active".to_string(),
                )
            } else {
                (
                    EvaluationPath::Reference,
                    "默认参考求值器 evaluate_active（预编译候选未启用）".to_string(),
                )
            };
            RuleExecutionPlan {
                rule_id: rule.id.clone(),
                rule_index,
                phase: rule.phase,
                priority: rule.priority,
                trigger: rule.plan.trigger.clone(),
                query_components: access.query_components.clone(),
                reads: access.reads.clone(),
                writes: access.writes.clone(),
                host_requests: access.host_requests.clone(),
                observe_system: format!(
                    "{}[RuleObserveSet({rule_index})]",
                    if direct {
                        "reserve_query_budget"
                    } else {
                        "observe_rule"
                    }
                ),
                evaluation_system,
                evaluation_kind,
                fused_partner,
                evaluation_path,
                evaluation_path_note,
            }
        })
        .collect();

    push_phase_barriers(
        phase,
        prefix,
        indices,
        rules,
        &evaluation_systems,
        &commit_system,
        barriers,
    );

    PhaseExecutionPlan {
        phase,
        ordered_sets: vec![observe_set, evaluate_set, commit_set],
        observation_systems,
        evaluation_systems,
        commit_system,
        rules: rule_plans,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_phase_barriers(
    phase: RulePhase,
    prefix: &str,
    indices: &[usize],
    rules: &[super::RuleRuntime],
    evaluation_systems: &[EvaluationSystemPlan],
    commit_system: &CommitSystemPlan,
    barriers: &mut Vec<SerialBarrier>,
) {
    let setup_system = format!("{prefix}_observe (ObservePhaseSet::Setup)");
    let validate_system = format!("validate_{prefix}_ids (ObservePhaseSet::Validate)");
    let finish_system = format!("{prefix}_observe_finish (ObservePhaseSet::Finish)");
    barriers.push(SerialBarrier {
        kind: SerialBarrierKind::ObserveSetup,
        phase: Some(phase),
        before: setup_system,
        after: validate_system.clone(),
        reason: "开始候选 tick/重置观察槽、求值计数与阶段观察快照",
    });
    if let Some(&first) = indices.first() {
        barriers.push(SerialBarrier {
            kind: SerialBarrierKind::IdentityValidation,
            phase: Some(phase),
            before: validate_system,
            after: format!("RuleObserveSet({first}) [{}]", rules[first].id),
            reason: "主体身份与数量预算校验完成后才执行规则观察",
        });
        for pair in indices.windows(2) {
            barriers.push(SerialBarrier {
                kind: SerialBarrierKind::ObserveRuleOrder,
                phase: Some(phase),
                before: format!("RuleObserveSet({}) [{}]", pair[0], rules[pair[0]].id),
                after: format!("RuleObserveSet({}) [{}]", pair[1], rules[pair[1]].id),
                reason:
                    "安装期将阶段内观察系统按规则索引串行链接（共用 ObserveFrame 求值预算计数）",
            });
        }
        let last = *indices.last().expect("non-empty phase indices");
        barriers.push(SerialBarrier {
            kind: SerialBarrierKind::ObserveFinish,
            phase: Some(phase),
            before: format!("RuleObserveSet({last}) [{}]", rules[last].id),
            after: finish_system.clone(),
            reason: "所有规则观察发布完成后冻结阶段观察快照",
        });
    } else {
        barriers.push(SerialBarrier {
            kind: SerialBarrierKind::ObserveFinish,
            phase: Some(phase),
            before: validate_system,
            after: finish_system.clone(),
            reason: "空阶段无规则观察系统，直接完成观察阶段",
        });
    }
    barriers.push(SerialBarrier {
        kind: SerialBarrierKind::ObserveToEvaluate,
        phase: Some(phase),
        before: format!(
            "{finish_system} / {}",
            runtime_set_label(match phase {
                RulePhase::EngineSimulate => RuntimeSet::SimulateObserve,
                RulePhase::EngineReaction => RuntimeSet::ReactionObserve,
            })
        ),
        after: runtime_set_label(match phase {
            RulePhase::EngineSimulate => RuntimeSet::SimulateEvaluate,
            RulePhase::EngineReaction => RuntimeSet::ReactionEvaluate,
        })
        .to_string(),
        reason:
            "FixedUpdate 阶段链 (Observe, Evaluate, Commit).chain()：冻结观察快照先于全部求值系统",
    });
    barriers.push(SerialBarrier {
        kind: SerialBarrierKind::EvaluateToCommit,
        phase: Some(phase),
        before: format!(
            "{}（{} 个求值系统）",
            runtime_set_label(match phase {
                RulePhase::EngineSimulate => RuntimeSet::SimulateEvaluate,
                RulePhase::EngineReaction => RuntimeSet::ReactionEvaluate,
            }),
            evaluation_systems.len()
        ),
        after: format!(
            "{} ({})",
            commit_system.system,
            runtime_set_label(commit_system.set)
        ),
        reason: "求值系统发布全部 Frame 槽后，单一提交系统收集全部 publication 再校验/应用写入",
    });
    barriers.push(SerialBarrier {
        kind: SerialBarrierKind::CommitMerge,
        phase: Some(phase),
        before: format!("{} 收集 publication", commit_system.system),
        after: "validate_writes + apply_writes".to_string(),
        reason: commit_system.duplicate_write_check,
    });
}

struct DependencyCollector<'a> {
    rules: &'a [super::RuleRuntime],
    entries: Vec<RuleDependency>,
    limit: usize,
    truncated: bool,
}

impl<'a> DependencyCollector<'a> {
    fn new(rules: &'a [super::RuleRuntime], limit: usize) -> Self {
        Self {
            rules,
            entries: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(
        &mut self,
        kind: DependencyKind,
        from_index: usize,
        to_index: usize,
        field: &str,
        detail: &'static str,
    ) -> bool {
        if self.entries.len() >= self.limit {
            self.truncated = true;
            return false;
        }
        self.entries.push(RuleDependency {
            kind,
            from_rule: self.rules[from_index].id.clone(),
            to_rule: self.rules[to_index].id.clone(),
            field: field.to_string(),
            detail,
        });
        true
    }
}

fn index_field_accesses<'a, F>(
    indices: &[usize],
    access_sets: &'a [RuleAccessSet],
    fields_of: F,
) -> BTreeMap<&'a str, Vec<usize>>
where
    F: Fn(&'a RuleAccessSet) -> &'a [String],
{
    let mut index: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    for &rule_index in indices {
        for field in fields_of(&access_sets[rule_index]) {
            index.entry(field.as_str()).or_default().push(rule_index);
        }
    }
    index
}

fn index_reaction_fields<'a>(
    indices: &[usize],
    access_sets: &'a [RuleAccessSet],
) -> BTreeMap<&'a str, Vec<usize>> {
    let mut index: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    for &rule_index in indices {
        let access = &access_sets[rule_index];
        for field in access.reads.iter().chain(access.writes.iter()) {
            let list = index.entry(field.as_str()).or_default();
            if list.last() != Some(&rule_index) {
                list.push(rule_index);
            }
        }
    }
    index
}

fn collect_dependencies(
    simulate_indices: &[usize],
    reaction_indices: &[usize],
    rules: &[super::RuleRuntime],
    access_sets: &[RuleAccessSet],
    limit: usize,
) -> (Vec<RuleDependency>, bool) {
    let mut collector = DependencyCollector::new(rules, limit);
    push_same_phase_dependencies(simulate_indices, access_sets, &mut collector);
    if !collector.truncated {
        push_same_phase_dependencies(reaction_indices, access_sets, &mut collector);
    }
    if !collector.truncated {
        push_cross_phase_dependencies(
            simulate_indices,
            reaction_indices,
            access_sets,
            &mut collector,
        );
    }
    collector.entries.sort_by(|a, b| {
        (
            a.kind,
            a.field.as_str(),
            a.from_rule.as_str(),
            a.to_rule.as_str(),
        )
            .cmp(&(
                b.kind,
                b.field.as_str(),
                b.from_rule.as_str(),
                b.to_rule.as_str(),
            ))
    });
    (collector.entries, collector.truncated)
}

fn push_same_phase_dependencies(
    indices: &[usize],
    access_sets: &[RuleAccessSet],
    collector: &mut DependencyCollector<'_>,
) {
    let writes_by_field = index_field_accesses(indices, access_sets, |access| &access.writes);
    let reads_by_field = index_field_accesses(indices, access_sets, |access| &access.reads);
    for (field, writers) in &writes_by_field {
        if let Some(readers) = reads_by_field.get(field) {
            for &writer in writers {
                for &reader in readers {
                    if writer == reader {
                        continue;
                    }
                    if !collector.push(
                        DependencyKind::SamePhaseReadWrite,
                        writer,
                        reader,
                        field,
                        "同阶段共享冻结观察快照：读方看不到本阶段写方提交，写入在提交阶段统一合并",
                    ) {
                        return;
                    }
                }
            }
        }
        for (position, &writer) in writers.iter().enumerate() {
            for &other_writer in writers.iter().skip(position + 1) {
                if !collector.push(
                    DependencyKind::SamePhaseWriteWrite,
                    writer,
                    other_writer,
                    field,
                    "同阶段同字段双写：提交前 validate_writes 按主体/组件/字段检测重复写，命中同一主体字段触发 DuplicateWrite",
                ) {
                    return;
                }
            }
        }
    }
}

fn push_cross_phase_dependencies(
    simulate_indices: &[usize],
    reaction_indices: &[usize],
    access_sets: &[RuleAccessSet],
    collector: &mut DependencyCollector<'_>,
) {
    let simulate_writes =
        index_field_accesses(simulate_indices, access_sets, |access| &access.writes);
    let reaction_fields = index_reaction_fields(reaction_indices, access_sets);
    for (field, writers) in &simulate_writes {
        let Some(reaction_rules) = reaction_fields.get(field) else {
            continue;
        };
        for &writer in writers {
            for &reaction_index in reaction_rules {
                if !collector.push(
                    DependencyKind::CrossPhaseCommitOrder,
                    writer,
                    reaction_index,
                    field,
                    "engine:simulate 提交位于 EngineSet::Decision，reaction 观察位于 EngineSet::Reaction；reaction 可见 simulate 已提交值",
                ) {
                    return;
                }
            }
        }
    }
}

fn runtime_set_label(set: RuntimeSet) -> &'static str {
    match set {
        RuntimeSet::SimulateObserve => "RuntimeSet::SimulateObserve",
        RuntimeSet::SimulateEvaluate => "RuntimeSet::SimulateEvaluate",
        RuntimeSet::SimulateCommit => "RuntimeSet::SimulateCommit",
        RuntimeSet::ReactionObserve => "RuntimeSet::ReactionObserve",
        RuntimeSet::ReactionEvaluate => "RuntimeSet::ReactionEvaluate",
        RuntimeSet::ReactionCommit => "RuntimeSet::ReactionCommit",
    }
}

fn host_argument_label(argument: HostRequestArgument) -> String {
    match argument {
        HostRequestArgument::None => "none".to_string(),
        HostRequestArgument::PositiveI32(value) => format!("positive_i32({value})"),
    }
}

/// 渲染确定性、可读的执行计划文本报告。
#[must_use]
pub fn render_execution_plan_report(report: &ExecutionPlanReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "执行计划报告 schema={}", report.schema_version);
    let _ = writeln!(out, "变体: {}", report.variant.label());
    let _ = writeln!(
        out,
        "安装期策略: eval={} fusion={}（仅报告；不安装 World/不推进固定步；候选不切换默认）",
        if report.policy.eval.automatic() {
            "AUTO"
        } else if report.policy.eval.enabled() {
            "PRECOMPILED_STEP_TOWARD"
        } else {
            "REFERENCE"
        },
        if report.policy.fusion.enabled() {
            "FUSED"
        } else {
            "REFERENCE"
        }
    );
    let _ = writeln!(out, "权威身份字节数: {}", report.identity_bytes);
    for phase in &report.phases {
        render_phase(&mut out, phase);
    }
    render_barriers(&mut out, &report.serial_barriers);
    render_dependencies(
        &mut out,
        &report.dependencies,
        report.dependency_limit,
        report.dependencies_truncated,
    );
    let relation = &report.layout_relation;
    let _ = writeln!(out, "\n与参考布局分析的关系:");
    let _ = writeln!(out, "  reference 布局: {}", relation.reference_layout);
    let _ = writeln!(
        out,
        "  layout_report 执行模式: {}（候选仅报告未应用；runtime_layout_changed={}）",
        relation.layout_report_execution_mode, relation.runtime_layout_changed
    );
    let _ = writeln!(out, "  权威身份字节数: {}", relation.identity_bytes);
    let _ = writeln!(out, "  说明: {}", relation.explanation);
    out
}

fn render_phase(out: &mut String, phase: &PhaseExecutionPlan) {
    let _ = writeln!(out, "\n阶段 {}:", phase.phase.name());
    let sets = phase
        .ordered_sets
        .iter()
        .map(|set| runtime_set_label(*set))
        .collect::<Vec<_>>()
        .join(" -> ");
    let _ = writeln!(out, "  真实系统集合链: {sets}");
    let _ = writeln!(out, "  观察系统（RuleObserveSet 串行顺序）:");
    if phase.observation_systems.is_empty() {
        let _ = writeln!(out, "    无");
    }
    for observation in &phase.observation_systems {
        let _ = writeln!(
            out,
            "    #{} {} rule={} rule_set={} set={} query=[{}]",
            observation.serial_order + 1,
            observation.system,
            observation.rule_id,
            observation.rule_set,
            runtime_set_label(observation.set),
            observation.query_components.join(", ")
        );
    }
    let _ = writeln!(out, "  求值系统:");
    if phase.evaluation_systems.is_empty() {
        let _ = writeln!(out, "    无");
    }
    for (index, system) in phase.evaluation_systems.iter().enumerate() {
        let _ = writeln!(
            out,
            "    #{} [{}] {} rules=[{}] set={}",
            index + 1,
            system.kind.label(),
            system.system,
            system.rules.join(", "),
            runtime_set_label(system.set)
        );
        let _ = writeln!(out, "      原因: {}", system.decision);
    }
    let commit = &phase.commit_system;
    let _ = writeln!(out, "  提交系统:");
    let _ = writeln!(
        out,
        "    {} set={} serial={} merged_rules=[{}]",
        commit.system,
        runtime_set_label(commit.set),
        commit.serial,
        commit.merged_rules.join(", ")
    );
    let _ = writeln!(out, "    merge_order=[{}]", commit.write_order.join(", "));
    let _ = writeln!(
        out,
        "    duplicate_write_check={}",
        commit.duplicate_write_check
    );
    let _ = writeln!(out, "  规则:");
    if phase.rules.is_empty() {
        let _ = writeln!(out, "    无");
    }
    for rule in &phase.rules {
        let _ = writeln!(
            out,
            "    {} phase={} priority={} trigger={:?}",
            rule.rule_id,
            rule.phase.name(),
            rule.priority,
            rule.trigger
        );
        let _ = writeln!(
            out,
            "      query=[{}] reads=[{}] writes=[{}]",
            rule.query_components.join(", "),
            rule.reads.join(", "),
            rule.writes.join(", ")
        );
        if rule.host_requests.is_empty() {
            let _ = writeln!(out, "      host_requests=none");
        } else {
            for request in &rule.host_requests {
                let _ = writeln!(
                    out,
                    "      host_request #{} op={} version={} rule_id={} phase={} argument={}",
                    request.action_index,
                    request.op,
                    request.version,
                    request.rule_id,
                    request.phase.name(),
                    host_argument_label(request.argument)
                );
            }
        }
        let _ = writeln!(
            out,
            "      observe_system={} evaluation_system={} evaluation_kind={} fused_partner={}",
            rule.observe_system,
            rule.evaluation_system,
            rule.evaluation_kind.label(),
            rule.fused_partner.as_deref().unwrap_or("无")
        );
        let _ = writeln!(
            out,
            "      evaluation_path={} note={}",
            rule.evaluation_path.label(),
            rule.evaluation_path_note
        );
    }
}

fn render_barriers(out: &mut String, barriers: &[SerialBarrier]) {
    let _ = writeln!(out, "\n串行屏障:");
    if barriers.is_empty() {
        let _ = writeln!(out, "  无");
        return;
    }
    for barrier in barriers {
        let scope = barrier
            .phase
            .map_or_else(|| "跨阶段".to_string(), |phase| phase.name().to_string());
        let _ = writeln!(
            out,
            "  [{}] {}: {} -> {} | {}",
            scope,
            barrier.kind.label(),
            barrier.before,
            barrier.after,
            barrier.reason
        );
    }
}

fn render_dependencies(
    out: &mut String,
    dependencies: &[RuleDependency],
    limit: usize,
    truncated: bool,
) {
    let status = if truncated {
        "已截断，不完整"
    } else {
        "完整"
    };
    let _ = writeln!(out, "\n规则依赖（上限 {limit}，{status}）:");
    if truncated {
        let _ = writeln!(
            out,
            "  警告: 依赖条目达到上限 {limit}，已停止枚举，本报告依赖图不完整（未列出剩余依赖）"
        );
    }
    if dependencies.is_empty() {
        let _ = writeln!(out, "  无");
        return;
    }
    for dependency in dependencies {
        let _ = writeln!(
            out,
            "  [{}] {} -> {} field={} | {}",
            dependency.kind.label(),
            dependency.from_rule,
            dependency.to_rule,
            dependency.field,
            dependency.detail
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::rules::{HostRequestCapability, HostRequestShape, RuleCapabilities};
    use crate::definition::{DeclarationFile, HostAuthorization};
    use crate::modding::{preflight_api4, ManifestInput};

    const ENGINE_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_COMPONENTS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_VIEWS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    const RULE_TEMPLATE: &str = r#"{
      "id": "__ID__",
      "phase": "engine:simulate",
      "priority": __PRIORITY__,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": { "all": [
        { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true }
      ] },
      "trigger": { "kind": "interval", "ticks": __TICKS__ },
      "actions": [{
        "op": "core:step_toward_i32",
        "write": "lab:thermal.current_mc",
        "target": { "field": "lab:thermal.target_mc" },
        "step": { "field": "lab:heater.step_mc" }
      }]
    }"#;

    const REACTION_RULE: &str = r#"{
      "id": "lab:react_req",
      "phase": "engine:reaction",
      "priority": 0,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": { "all": [
        { "op": "core:lte", "left": { "field": "lab:thermal.current_mc" }, "right": 20500 }
      ] },
      "trigger": { "kind": "on_enter" },
      "actions": [{ "op": "lab:react", "amount": 2 }]
    }"#;

    fn rule(id: &str, priority: i16, ticks: u32) -> String {
        RULE_TEMPLATE
            .replace("__ID__", id)
            .replace("__PRIORITY__", &priority.to_string())
            .replace("__TICKS__", &ticks.to_string())
    }

    fn compile_plan_source(source: &str, capabilities: &RuleCapabilities) -> CompiledSimulation {
        let manifest = r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc","data/prototypes.jsonc"],"rules":["rules/plan.jsonc"],"views":["views/thermal.jsonc"]}"#;
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", manifest),
        ])
        .expect("preflight execution plan fixture")
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/plan.jsonc", source)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            capabilities,
        )
        .expect("compile execution plan fixture")
    }

    fn plan_simulation() -> CompiledSimulation {
        let source = format!(
            r#"{{"schema": 2, "definitions": [{}, {}, {}, {}], "overrides": []}}"#,
            rule("lab:sim_a", 0, 7),
            rule("lab:sim_b", 1, 5),
            rule("lab:sim_c", 2, 5),
            REACTION_RULE
        );
        let mut capabilities = RuleCapabilities::with_core_ops();
        capabilities.enable_reaction();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:react",
                1,
                "lab:react_req",
                [RulePhase::EngineReaction],
                HostRequestShape::PositiveI32Amount,
            ))
            .expect("register host request");
        compile_plan_source(&source, &capabilities)
    }

    #[test]
    fn default_report_uses_real_planner_and_complete_access_sets() {
        let simulation = plan_simulation();
        let report = build_default_execution_plan_report(&simulation);
        assert_eq!(
            report,
            build_execution_plan_report(&simulation, ExecutionPlanPolicy::DEFAULT)
        );
        assert_eq!(report.variant, ExecutionPlanVariant::Default);
        assert_eq!(report.policy.eval, EvalPolicy::AUTO);
        assert!(!report.policy.fusion.enabled());

        let simulate = report.phase(RulePhase::EngineSimulate).unwrap();
        assert_eq!(
            simulate.ordered_sets,
            vec![
                RuntimeSet::SimulateObserve,
                RuntimeSet::SimulateEvaluate,
                RuntimeSet::SimulateCommit,
            ]
        );
        assert_eq!(
            simulate
                .observation_systems
                .iter()
                .map(|system| system.rule_id.as_str())
                .collect::<Vec<_>>(),
            vec!["lab:sim_a", "lab:sim_b", "lab:sim_c"]
        );
        assert_eq!(
            simulate
                .observation_systems
                .iter()
                .map(|system| system.rule_set.as_str())
                .collect::<Vec<_>>(),
            vec![
                "RuleObserveSet(1)",
                "RuleObserveSet(2)",
                "RuleObserveSet(3)"
            ]
        );
        assert_eq!(simulate.evaluation_systems.len(), 3);
        assert!(simulate
            .evaluation_systems
            .iter()
            .all(|system| system.kind == EvaluationKind::Independent
                && system.rules.len() == 1
                && system.decision.contains("默认")));

        let sim_a = report.rule("lab:sim_a").unwrap();
        assert_eq!(sim_a.writes, vec!["lab:thermal.current_mc"]);
        // step_toward_i32 隐式读取写入字段旧值，必须出现在完整读集合中。
        assert_eq!(
            sim_a.reads,
            vec![
                "lab:heater.enabled",
                "lab:heater.step_mc",
                "lab:thermal.current_mc",
                "lab:thermal.target_mc",
            ]
        );
        assert_eq!(sim_a.evaluation_path, EvaluationPath::Backend);
        assert_eq!(sim_a.evaluation_kind, EvaluationKind::Independent);
        assert_eq!(sim_a.fused_partner, None);

        let reaction = report.rule("lab:react_req").unwrap();
        assert_eq!(reaction.host_requests.len(), 1);
        let request = &reaction.host_requests[0];
        assert_eq!(request.action_index, 0);
        assert_eq!(request.op, "lab:react");
        assert_eq!(request.version, 1);
        assert_eq!(request.rule_id, "lab:react_req");
        assert_eq!(request.phase, RulePhase::EngineReaction);
        assert_eq!(request.argument, HostRequestArgument::PositiveI32(2));

        assert!(report.serial_barriers.iter().any(|barrier| {
            barrier.kind == SerialBarrierKind::ObserveRuleOrder
                && barrier.phase == Some(RulePhase::EngineSimulate)
        }));
        assert!(report.serial_barriers.iter().any(|barrier| {
            barrier.kind == SerialBarrierKind::EvaluateToCommit
                && barrier.phase == Some(RulePhase::EngineReaction)
        }));
        assert!(report.serial_barriers.iter().any(|barrier| {
            barrier.kind == SerialBarrierKind::CrossPhase && barrier.phase.is_none()
        }));

        assert!(report.dependencies.iter().any(|dependency| {
            dependency.kind == DependencyKind::SamePhaseReadWrite
                && dependency.from_rule == "lab:sim_a"
                && dependency.to_rule == "lab:sim_b"
                && dependency.field == "lab:thermal.current_mc"
        }));
        assert!(report.dependencies.iter().any(|dependency| {
            dependency.kind == DependencyKind::SamePhaseWriteWrite
                && dependency.from_rule == "lab:sim_a"
                && dependency.to_rule == "lab:sim_b"
                && dependency.field == "lab:thermal.current_mc"
        }));
        assert!(report.dependencies.iter().any(|dependency| {
            dependency.kind == DependencyKind::CrossPhaseCommitOrder
                && dependency.from_rule == "lab:sim_b"
                && dependency.to_rule == "lab:react_req"
                && dependency.field == "lab:thermal.current_mc"
        }));
        assert_eq!(report.dependency_limit, MAX_EXECUTION_PLAN_DEPENDENCIES);
        assert!(!report.dependencies_truncated);
        assert!(report.dependencies_complete());
        let dependency_index: Vec<(DependencyKind, &str, &str)> = report
            .dependencies
            .iter()
            .map(|dependency| {
                (
                    dependency.kind,
                    dependency.from_rule.as_str(),
                    dependency.to_rule.as_str(),
                )
            })
            .collect();
        assert_eq!(
            dependency_index,
            vec![
                (DependencyKind::SamePhaseReadWrite, "lab:sim_a", "lab:sim_b"),
                (DependencyKind::SamePhaseReadWrite, "lab:sim_a", "lab:sim_c"),
                (DependencyKind::SamePhaseReadWrite, "lab:sim_b", "lab:sim_a"),
                (DependencyKind::SamePhaseReadWrite, "lab:sim_b", "lab:sim_c"),
                (DependencyKind::SamePhaseReadWrite, "lab:sim_c", "lab:sim_a"),
                (DependencyKind::SamePhaseReadWrite, "lab:sim_c", "lab:sim_b"),
                (
                    DependencyKind::SamePhaseWriteWrite,
                    "lab:sim_a",
                    "lab:sim_b"
                ),
                (
                    DependencyKind::SamePhaseWriteWrite,
                    "lab:sim_a",
                    "lab:sim_c"
                ),
                (
                    DependencyKind::SamePhaseWriteWrite,
                    "lab:sim_b",
                    "lab:sim_c"
                ),
                (
                    DependencyKind::CrossPhaseCommitOrder,
                    "lab:sim_a",
                    "lab:react_req"
                ),
                (
                    DependencyKind::CrossPhaseCommitOrder,
                    "lab:sim_b",
                    "lab:react_req"
                ),
                (
                    DependencyKind::CrossPhaseCommitOrder,
                    "lab:sim_c",
                    "lab:react_req"
                ),
            ]
        );
        assert!(report
            .dependencies
            .iter()
            .all(|dependency| dependency.field == "lab:thermal.current_mc"));
        assert_eq!(
            report.layout_relation.layout_report_execution_mode,
            "reference"
        );
        assert!(!report.layout_relation.runtime_layout_changed);
        assert_eq!(report.layout_relation.identity_bytes, report.identity_bytes);
        let rendered = report.render();
        assert!(rendered.contains("执行计划报告 schema=1"));
        assert!(rendered.contains("default(宿主后端或 Cranelift JIT)"));
        assert!(rendered.contains("reads=[lab:heater.enabled, lab:heater.step_mc, lab:thermal.current_mc, lab:thermal.target_mc]"));
        assert!(rendered.contains("host_request #0 op=lab:react version=1"));
        assert!(rendered.contains("与参考布局分析的关系"));
    }

    #[test]
    fn candidate_report_matches_actual_fused_batches_and_marks_precompiled_path() {
        let simulation = plan_simulation();
        let default = build_default_execution_plan_report(&simulation);
        let candidate = build_candidate_execution_plan_report(&simulation);
        assert_eq!(candidate.variant, ExecutionPlanVariant::Candidate);
        assert!(candidate.policy.eval.enabled());
        assert!(candidate.policy.fusion.enabled());

        let simulate = candidate.phase(RulePhase::EngineSimulate).unwrap();
        assert_eq!(
            simulate
                .evaluation_systems
                .iter()
                .map(|system| system.kind)
                .collect::<Vec<_>>(),
            vec![EvaluationKind::Independent, EvaluationKind::FusedPair]
        );
        assert_eq!(simulate.evaluation_systems[0].rules, vec!["lab:sim_a"]);
        assert!(simulate.evaluation_systems[0]
            .decision
            .contains("触发计划不同"));
        assert_eq!(
            simulate.evaluation_systems[1].rules,
            vec!["lab:sim_b", "lab:sim_c"]
        );
        assert!(simulate.evaluation_systems[1].decision.contains("融合配对"));

        let sim_a = candidate.rule("lab:sim_a").unwrap();
        assert_eq!(sim_a.evaluation_kind, EvaluationKind::Independent);
        assert_eq!(sim_a.fused_partner, None);
        assert_eq!(sim_a.evaluation_path, EvaluationPath::PrecompiledCandidate);
        let sim_b = candidate.rule("lab:sim_b").unwrap();
        assert_eq!(sim_b.evaluation_kind, EvaluationKind::FusedPair);
        assert_eq!(sim_b.fused_partner.as_deref(), Some("lab:sim_c"));
        assert_eq!(sim_b.evaluation_path, EvaluationPath::PrecompiledCandidate);
        let sim_c = candidate.rule("lab:sim_c").unwrap();
        assert_eq!(sim_c.evaluation_kind, EvaluationKind::FusedPair);
        assert_eq!(sim_c.fused_partner.as_deref(), Some("lab:sim_b"));
        assert_eq!(sim_c.evaluation_path, EvaluationPath::PrecompiledCandidate);

        let reaction = candidate.rule("lab:react_req").unwrap();
        assert_eq!(reaction.evaluation_kind, EvaluationKind::Independent);
        // 宿主请求动作不支持预编译模板，候选下真实路径回退参考求值器。
        assert_eq!(reaction.evaluation_path, EvaluationPath::Reference);
        assert!(reaction.evaluation_path_note.contains("回退"));

        // 融合与预编译只改变系统外壳/求值路径，不改变读写依赖与串行点；
        // 融合后 simulate 求值系统由 3 个降为 2 个，屏障标注随真实系统数更新。
        assert_eq!(candidate.dependencies, default.dependencies);
        let mut expected_barriers = default.serial_barriers.clone();
        let simulate_eval_to_commit = expected_barriers
            .iter_mut()
            .find(|barrier| {
                barrier.kind == SerialBarrierKind::EvaluateToCommit
                    && barrier.phase == Some(RulePhase::EngineSimulate)
            })
            .expect("simulate evaluate-to-commit barrier");
        simulate_eval_to_commit.before = "RuntimeSet::SimulateEvaluate（2 个求值系统）".to_string();
        assert_eq!(candidate.serial_barriers, expected_barriers);
        let rendered = candidate.render();
        assert!(rendered.contains("candidate(候选，仅报告未切换默认)"));
        assert!(rendered.contains("FUSED"));
        assert!(rendered.contains("PRECOMPILED_STEP_TOWARD"));
        assert!(rendered.contains("fused_pair(融合二元组)"));
    }

    #[test]
    fn dense_same_field_dependencies_stop_at_limit_and_mark_incomplete() {
        let count = 128usize;
        let definitions = (0..count)
            .map(|index| rule(&format!("lab:dense_{index:03}"), 0, 5))
            .collect::<Vec<_>>();
        let source = format!(
            r#"{{"schema": 2, "definitions": [{}], "overrides": []}}"#,
            definitions.join(",")
        );
        let simulation = compile_plan_source(&source, &RuleCapabilities::with_core_ops());
        let report = build_default_execution_plan_report(&simulation);
        assert_eq!(report.dependency_limit, 8_192);
        assert_eq!(report.dependency_limit, MAX_EXECUTION_PLAN_DEPENDENCIES);
        assert!(report.dependencies_truncated);
        assert!(!report.dependencies_complete());
        assert_eq!(report.dependencies.len(), MAX_EXECUTION_PLAN_DEPENDENCIES);
        assert!(report
            .dependencies
            .iter()
            .all(|dependency| dependency.field == "lab:thermal.current_mc"));
        // 128 条同字段读写规则潜在条目为 1.5 * n * (n - 1) = 24384 > 8192。
        assert!(count * (count - 1) * 3 / 2 > MAX_EXECUTION_PLAN_DEPENDENCIES);
        let rendered = report.render();
        assert!(rendered.contains("已截断，不完整"));
        assert!(rendered.contains("依赖图不完整"));
    }
}

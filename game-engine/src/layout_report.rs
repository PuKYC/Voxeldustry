//! RFC §6 / §14 M8 布局报告：只读分析真实 [`CompiledSimulation`] 的动态布局候选。
//!
//! 本模块不创建 `World`、不修改运行布局、不触碰冻结定义或权威身份。报告固定以
//! `reference` 执行模式输出：每个逻辑动态组件对应一个物理动态组件，字段按
//! `FieldId` 升序排列，对齐 1（`i32` 4 字节、`bool` 1 字节）。候选只用于解释和
//! 离线评审，不会被应用。
//!
//! 定义可以推导原型同现、规则阶段读写表、字段消费者（存档/复制/表现）与参考
//! 字节布局；运行期冷热访问、组件独立增删、同现样本以及定义外宿主系统读取无法
//! 由定义可靠得到，必须由 [`LayoutRuntimeInput`] 显式给出，否则报告明确标为
//! “未知”并拒绝依赖这些数据的候选。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::definition::rules::HostRequestArgument;
use crate::definition::{
    Access, ActionPlan, CompiledSimulation, ComponentDefinition, ConditionPlan, RulePhase,
    ValueExpr, ValueType, STABLE_ENTITY_ID_BINDING,
};

/// 布局报告结构版本。
pub(crate) const REPORT_SCHEMA_VERSION: u32 = 1;

/// 报告固定声明的执行模式；本模块永远不会应用布局优化。
pub(crate) const EXECUTION_MODE: &str = "reference";

/// 未提供显式热度阈值时使用的默认阈值（总访问次数 >= 1 视为热字段）。
pub(crate) const DEFAULT_HOT_THRESHOLD: u64 = 1;

/// 显式运行输入 JSON 的字节硬上限；CLI `--layout-input` 最多读取这么多样本，
/// 超过即拒绝，避免无界读取耗尽内存。
pub const MAX_LAYOUT_INPUT_BYTES: u64 = 256 * 1024;

/// 布局报告分析的硬上限。所有预估都使用 checked 运算；超限在枚举组件对/
/// 原型/规则/访问表之前返回 [`LayoutReportError::WorkLimitExceeded`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LayoutReportLimits {
    /// 显式运行输入数组的总项数上限。
    pub max_input_items: u64,
    /// `--layout-input` 文件/字节流读取上限。
    pub max_input_bytes: u64,
    /// 动态组件两两配对数上限。
    pub max_dynamic_pairs: u64,
    /// 组件对 × 原型枚举次数上限。
    pub max_pair_prototype_checks: u64,
    /// 组件对 × 规则查询检查次数上限。
    pub max_pair_rule_checks: u64,
    /// 规则访问表上限（同时在预估中作为每条规则访问上界）。
    pub max_rule_accesses: u64,
    /// 动态字段 × 规则访问上界检查次数上限。
    pub max_field_rule_access_checks: u64,
    /// 组件对 × 规则访问上界检查次数上限（合并冲突分析）。
    pub max_pair_rule_access_checks: u64,
    /// 基线 + 每个合并候选的规则对检查次数上限。
    pub max_rule_pair_checks: u64,
    /// 候选布局数量上限。
    pub max_candidates: u64,
    /// 候选数 × 规则访问上界检查次数上限。
    pub max_candidate_rule_access_checks: u64,
}

impl LayoutReportLimits {
    /// 默认硬上限；报告成功时会把实际使用的上限记录在 [`LayoutReport::limits`]。
    pub const HARD: Self = Self {
        max_input_items: 65_536,
        max_input_bytes: MAX_LAYOUT_INPUT_BYTES,
        max_dynamic_pairs: 16_384,
        max_pair_prototype_checks: 131_072,
        max_pair_rule_checks: 131_072,
        max_rule_accesses: 65_536,
        max_field_rule_access_checks: 2_000_000,
        max_pair_rule_access_checks: 1_000_000,
        max_rule_pair_checks: 2_000_000,
        max_candidates: 32_768,
        max_candidate_rule_access_checks: 2_000_000,
    };
}

impl Default for LayoutReportLimits {
    fn default() -> Self {
        Self::HARD
    }
}

/// 通过 checked 预估得到的确定性工作量。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayoutWorkEstimate {
    pub input_items: u64,
    pub dynamic_components: u64,
    pub dynamic_fields: u64,
    pub prototypes: u64,
    pub rules: u64,
    pub dynamic_pairs: u64,
    pub pair_prototype_checks: u64,
    pub pair_rule_checks: u64,
    pub rule_accesses_upper_bound: u64,
    pub field_rule_access_checks: u64,
    pub pair_rule_access_checks: u64,
    pub rule_pairs: u64,
    pub rule_pair_checks: u64,
    pub candidates_upper_bound: u64,
    pub candidate_rule_access_checks: u64,
}

/// 报告声明的执行模式。默认且当前唯一模式为 [`ExecutionMode::Reference`]。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExecutionMode {
    /// 参考路径：保留逻辑组件一对一动态布局，仅输出报告。
    #[default]
    Reference,
}

impl ExecutionMode {
    /// 稳定可读标签。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reference => EXECUTION_MODE,
        }
    }
}

/// 显式运行观测输入；缺省时报告将所有依赖运行数据的结论标为“未知”。
///
/// 数组元素顺序不参与报告结果：构造时按组件/字段/稳定 ID 规范化排序；重复项会被
/// 拒绝。`field_accesses` 是采样窗口内的显式字段访问总计数（可包含规则、宿主原生
/// 系统、存档、复制、投影与回滚的读取/写入），未列出的字段热度视为未知；列出的
/// 字段即使 `reads = writes = 0` 也视为“已知为冷”。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutRuntimeInput {
    /// 显式观察窗口的固定步数；未提供时为未知。
    pub(crate) ticks_observed: Option<u64>,
    /// 总访问次数达到该值视为热字段；必须 >= 1，缺省使用
    /// [`DEFAULT_HOT_THRESHOLD`]。
    pub(crate) hot_threshold: Option<u64>,
    /// 逐字段显式访问计数；缺失字段记为未知。
    pub(crate) field_accesses: Vec<FieldAccessObservation>,
    /// 逐动态组件显式增删计数；缺失组件记为未知。
    pub(crate) component_mutations: Vec<ComponentMutationObservation>,
    /// 逐动态组件对显式同现/独立增删观测；缺失组件对记为未知。
    pub(crate) component_pairs: Vec<ComponentPairObservation>,
}

/// 单字段的运行访问计数。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FieldAccessObservation {
    /// 逻辑组件 ID。
    pub component: String,
    /// 组件内字段名。
    pub field: String,
    /// 采样窗口内读取次数。
    #[serde(default)]
    pub reads: u64,
    /// 采样窗口内写入次数。
    #[serde(default)]
    pub writes: u64,
}

/// 单个动态组件的运行增删计数。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComponentMutationObservation {
    /// 逻辑组件 ID。
    pub component: String,
    /// 显式观测到的组件添加次数。
    #[serde(default)]
    pub adds: u64,
    /// 显式观测到的组件移除次数。
    #[serde(default)]
    pub removes: u64,
}

/// 两个动态组件的运行同现与独立增删观测。
///
/// `a` / `b` 的输入顺序无关；内部按稳定类型 ID、组件 ID 规范化，并同步交换
/// `only_a`/`only_b` 与 `independent_*_a`/`independent_*_b`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComponentPairObservation {
    /// 第一个组件 ID。
    pub a: String,
    /// 第二个组件 ID。
    pub b: String,
    /// 两个组件同时存在的样本数。
    #[serde(default)]
    pub co_present: u64,
    /// 仅存在 `a` 的样本数。
    #[serde(default)]
    pub only_a: u64,
    /// 仅存在 `b` 的样本数。
    #[serde(default)]
    pub only_b: u64,
    /// 观测到仅对 `a` 独立添加的次数。
    #[serde(default)]
    pub independent_add_a: u64,
    /// 观测到仅对 `b` 独立添加的次数。
    #[serde(default)]
    pub independent_add_b: u64,
    /// 观测到仅移除 `a` 的次数。
    #[serde(default)]
    pub independent_remove_a: u64,
    /// 观测到仅移除 `b` 的次数。
    #[serde(default)]
    pub independent_remove_b: u64,
}

/// 布局报告显式输入校验错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutReportError {
    /// 输入引用了冻结定义中不存在的组件。
    UnknownComponent(String),
    /// 输入引用了原生/只读组件；布局候选仅分析动态组件。
    NonDynamicComponent(String),
    /// 输入引用了组件中不存在的字段。
    UnknownField { component: String, field: String },
    /// 同一字段出现多次显式访问观测。
    DuplicateFieldObservation { component: String, field: String },
    /// 同一组件出现多次显式增删观测。
    DuplicateComponentMutation(String),
    /// 组件对非法（相同组件）。
    InvalidPair { a: String, b: String },
    /// 同一规范化组件对出现多次观测。
    DuplicatePairObservation { a: String, b: String },
    /// `hot_threshold` 显式给了 0。
    InvalidHotThreshold,
    /// 预估工作量在 checked 运算中溢出。
    WorkEstimateOverflow { metric: &'static str },
    /// 预估工作量超过硬上限；在构造大集合与枚举前返回。
    WorkLimitExceeded {
        metric: &'static str,
        estimated: u64,
        limit: u64,
    },
}

impl fmt::Display for LayoutReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownComponent(component) => write!(f, "未知组件 {component}"),
            Self::NonDynamicComponent(component) => {
                write!(f, "组件 {component} 不是可分析的动态组件")
            }
            Self::UnknownField { component, field } => {
                write!(f, "组件 {component} 不存在字段 {field}")
            }
            Self::DuplicateFieldObservation { component, field } => {
                write!(f, "字段 {component}.{field} 重复提供运行访问观测")
            }
            Self::DuplicateComponentMutation(component) => {
                write!(f, "组件 {component} 重复提供运行增删观测")
            }
            Self::InvalidPair { a, b } => {
                write!(f, "非法组件对 {a} <-> {b}：两个组件必须不同")
            }
            Self::DuplicatePairObservation { a, b } => {
                write!(f, "组件对 {a} <-> {b} 重复提供运行观测")
            }
            Self::InvalidHotThreshold => write!(f, "hot_threshold 必须 >= 1"),
            Self::WorkEstimateOverflow { metric } => {
                write!(f, "布局报告工作量预估溢出（{metric}）")
            }
            Self::WorkLimitExceeded {
                metric,
                estimated,
                limit,
            } => write!(
                f,
                "布局报告工作量超过硬上限 {metric}: 预估={estimated} 上限={limit}；已提前拒绝，未枚举大集合"
            ),
        }
    }
}

impl std::error::Error for LayoutReportError {}

/// 指向动态组件内某个字段的稳定引用。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct FieldRef {
    pub component: String,
    pub field: String,
}

impl FieldRef {
    /// 构造字段引用。
    #[must_use]
    pub fn new(component: impl Into<String>, field: impl Into<String>) -> Self {
        Self {
            component: component.into(),
            field: field.into(),
        }
    }
}

impl fmt::Display for FieldRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.component, self.field)
    }
}

/// 字段冷热判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hotness {
    Hot,
    Cold,
    Unknown,
}

/// 组件在参考动态布局中的存储形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComponentStorageKind {
    Dynamic,
    NativeIdentity,
    Native,
}

/// 定义可知的字段消费者。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FieldConsumer {
    Persist,
    Replication,
    Presentation,
}

/// 定义摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DefinitionSummary {
    pub components: usize,
    pub dynamic_components: usize,
    pub native_components: usize,
    pub prototypes: usize,
    pub rules: usize,
    pub views: usize,
}

/// 组件参考布局摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComponentLayoutSummary {
    pub id: String,
    pub type_id: u32,
    pub version: u32,
    pub storage: ComponentStorageKind,
    pub persist: bool,
    pub access: Access,
    pub field_count: usize,
    pub reference_bytes: usize,
    pub reference_layout: String,
}

/// 动态字段布局与访问剖面。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FieldLayoutProfile {
    pub component: String,
    pub field: String,
    pub field_id: u32,
    pub value_type: ValueType,
    pub offset: usize,
    pub size: usize,
    pub hotness: Hotness,
    pub observed_reads: Option<u64>,
    pub observed_writes: Option<u64>,
    pub consumers: Vec<FieldConsumer>,
    pub rule_reads: Vec<String>,
    pub rule_deferred_writes: Vec<String>,
    pub rule_direct_writes: Vec<String>,
}

/// 规则访问阶段：查询观察、纯求值、提交。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleAccessStage {
    Observe,
    Evaluate,
    Commit,
}

/// 规则访问种类；要求存在、只读、延迟写、直接写、结构变更与事件分开记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleAccessKind {
    Required,
    Read,
    DeferredWrite,
    DirectWrite,
    StructuralChange,
    Event,
}

/// 规则阶段 × 逻辑字段/组件的访问表项。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RuleAccess {
    pub phase: RulePhase,
    pub rule_id: String,
    pub stage: RuleAccessStage,
    pub kind: RuleAccessKind,
    pub target: String,
    pub component: Option<String>,
    pub field: Option<String>,
    pub detail: Option<String>,
}

/// 组件对的运行观测快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PairRuntimeReport {
    pub co_present: u64,
    pub only_a: u64,
    pub only_b: u64,
    pub independent_add_a: u64,
    pub independent_add_b: u64,
    pub independent_remove_a: u64,
    pub independent_remove_b: u64,
}

/// 动态组件对的同现/独立增删报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComponentPairReport {
    pub a: String,
    pub b: String,
    pub prototypes_both: Vec<String>,
    pub prototypes_only_a: Vec<String>,
    pub prototypes_only_b: Vec<String>,
    pub runtime: Option<PairRuntimeReport>,
}

/// 单个动态组件的运行增删观测报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComponentMutationReport {
    pub component: String,
    pub adds: Option<u64>,
    pub removes: Option<u64>,
}

/// 规则在物理组件上的访问模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleAccessMode {
    Read,
    DeferredWrite,
    DirectWrite,
}

/// 同一阶段同一物理组件上的规则读写冲突。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RuleConflict {
    pub phase: RulePhase,
    pub physical_component: String,
    pub rule_a: String,
    pub modes_a: Vec<RuleAccessMode>,
    pub rule_b: String,
    pub modes_b: Vec<RuleAccessMode>,
}

/// 候选布局的字节/组件数量估算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayoutSavings {
    pub reference_bytes: usize,
    pub candidate_bytes: usize,
    pub bytes_delta: i64,
    pub physical_components_before: usize,
    pub physical_components_after: usize,
    pub hot_bytes_before: Option<usize>,
    pub hot_bytes_after: Option<usize>,
    pub avoided_cold_bytes_per_hot_access: Option<usize>,
}

/// 候选变化类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LayoutCandidateKind {
    FieldReorder,
    HotColdSplit,
    ComponentMerge,
}

impl LayoutCandidateKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FieldReorder => "field_reorder",
            Self::HotColdSplit => "hot_cold_split",
            Self::ComponentMerge => "component_merge",
        }
    }
}

/// 候选决定：硬性拒绝，或通过分析但因 reference 模式未应用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CandidateDecision {
    Rejected,
    EligibleNotApplied,
}

impl CandidateDecision {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rejected => "rejected(拒绝)",
            Self::EligibleNotApplied => "eligible_not_applied(仅报告未应用)",
        }
    }
}

/// 单个布局候选的完整分析记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayoutCandidate {
    pub id: String,
    pub kind: LayoutCandidateKind,
    pub components: Vec<String>,
    pub affected_rules: Vec<String>,
    pub hot_fields: Vec<FieldRef>,
    pub cold_fields: Vec<FieldRef>,
    pub unknown_hotness_fields: Vec<FieldRef>,
    pub added_conflicts: Vec<RuleConflict>,
    pub savings: LayoutSavings,
    pub costs: Vec<String>,
    pub decision: CandidateDecision,
    pub rejection_reasons: Vec<String>,
    pub deferral_reasons: Vec<String>,
    pub notes: Vec<String>,
}

/// 确定性、可读的 M8 动态布局报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutReport {
    pub(crate) schema_version: u32,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) runtime_layout_changed: bool,
    pub(crate) limits: LayoutReportLimits,
    pub(crate) work_estimate: LayoutWorkEstimate,
    pub(crate) identity_bytes: usize,
    pub(crate) ticks_observed: Option<u64>,
    pub(crate) hot_threshold: u64,
    pub(crate) hot_threshold_is_default: bool,
    pub(crate) definition_summary: DefinitionSummary,
    pub(crate) components: Vec<ComponentLayoutSummary>,
    pub(crate) fields: Vec<FieldLayoutProfile>,
    pub(crate) rule_accesses: Vec<RuleAccess>,
    pub(crate) baseline_read_write_conflicts: Vec<RuleConflict>,
    pub(crate) co_presence: Vec<ComponentPairReport>,
    pub(crate) component_mutations: Vec<ComponentMutationReport>,
    pub(crate) unknown_runtime_data: Vec<String>,
    pub(crate) candidates: Vec<LayoutCandidate>,
}

impl LayoutReport {
    /// 渲染确定性文本报告。
    #[must_use]
    pub(crate) fn render(&self) -> String {
        render_layout_report(self)
    }

    /// 候选数量统计。
    #[must_use]
    pub(crate) fn candidate_counts(&self) -> (usize, usize, usize) {
        let denied = self
            .candidates
            .iter()
            .filter(|candidate| candidate.decision == CandidateDecision::Rejected)
            .count();
        let deferred = self.candidates.len().saturating_sub(denied);
        (self.candidates.len(), denied, deferred)
    }
}

impl fmt::Display for LayoutReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// 构造确定性格局报告；不更改模拟定义、运行布局或权威身份。
pub fn build_layout_report(
    simulation: &CompiledSimulation,
    input: &LayoutRuntimeInput,
) -> Result<LayoutReport, LayoutReportError> {
    build_layout_report_with_limits(simulation, input, &LayoutReportLimits::default())
}

/// 使用调用方给定的硬上限构造布局报告；适合边界测试或宿主收紧预算。
pub(crate) fn build_layout_report_with_limits(
    simulation: &CompiledSimulation,
    input: &LayoutRuntimeInput,
    limits: &LayoutReportLimits,
) -> Result<LayoutReport, LayoutReportError> {
    if input.hot_threshold == Some(0) {
        return Err(LayoutReportError::InvalidHotThreshold);
    }
    // 先做 checked 预估并校验硬上限：超限时不会校验输入映射、不会构造组件对/
    // 原型字符串/候选，也不会枚举规则对，避免合法大包因克隆耗尽内存。
    let work_estimate = estimate_layout_work_checked(simulation, input, limits)?;
    let validated = validate_input(simulation, input)?;
    let hot_threshold = input.hot_threshold.unwrap_or(DEFAULT_HOT_THRESHOLD);
    let dynamic_components = sorted_dynamic_components(simulation.definition());
    let components = build_component_summaries(simulation.definition());
    let rule_accesses = collect_rule_accesses(simulation);
    let fields = build_field_profiles(
        simulation,
        &dynamic_components,
        &validated.field_access,
        &rule_accesses,
        hot_threshold,
    );
    let baseline_read_write_conflicts = collect_rule_conflicts(&rule_accesses, None);
    let co_presence = build_pair_reports(simulation, &dynamic_components, &validated.pairs);
    let component_mutations =
        build_component_mutation_reports(&dynamic_components, &validated.mutations);
    let unknown_runtime_data = collect_unknown_runtime_data(
        input,
        &dynamic_components,
        &validated,
        &fields,
        &co_presence,
    );
    let context = CandidateContext {
        simulation,
        dynamic_components: &dynamic_components,
        fields: &fields,
        rule_accesses: &rule_accesses,
        baseline_conflicts: &baseline_read_write_conflicts,
        co_presence: &co_presence,
    };
    let candidates = build_candidates(&context);
    let definition = simulation.definition();
    let definition_summary = DefinitionSummary {
        components: definition.components().count(),
        dynamic_components: dynamic_components.len(),
        native_components: definition
            .components()
            .count()
            .saturating_sub(dynamic_components.len()),
        prototypes: definition.prototypes().count(),
        rules: simulation.rules().len(),
        views: simulation.views().views().count(),
    };
    Ok(LayoutReport {
        schema_version: REPORT_SCHEMA_VERSION,
        execution_mode: ExecutionMode::Reference,
        runtime_layout_changed: false,
        limits: *limits,
        work_estimate,
        identity_bytes: simulation.simulation_identity_bytes().len(),
        ticks_observed: input.ticks_observed,
        hot_threshold,
        hot_threshold_is_default: input.hot_threshold.is_none(),
        definition_summary,
        components,
        fields,
        rule_accesses,
        baseline_read_write_conflicts,
        co_presence,
        component_mutations,
        unknown_runtime_data,
        candidates,
    })
}

/// 在构造任何大集合前用 checked 运算预估布局报告工作量并校验硬上限。
///
/// 预估只遍历已冻结的组件/规则计划，不克隆字符串、不构造组件对/候选；任何
/// 乘法/加法溢出或超过 [`LayoutReportLimits`] 都会返回结构化诊断。
pub(crate) fn estimate_layout_work_checked(
    simulation: &CompiledSimulation,
    input: &LayoutRuntimeInput,
    limits: &LayoutReportLimits,
) -> Result<LayoutWorkEstimate, LayoutReportError> {
    let input_items = metric_u64(input.field_accesses.len(), "input_items")?;
    let input_items = checked_add_metric(
        input_items,
        metric_u64(input.component_mutations.len(), "input_items")?,
        "input_items",
    )?;
    let input_items = checked_add_metric(
        input_items,
        metric_u64(input.component_pairs.len(), "input_items")?,
        "input_items",
    )?;
    ensure_limit("input_items", input_items, limits.max_input_items)?;

    let definition = simulation.definition();
    let mut dynamic_components = 0u64;
    let mut dynamic_fields = 0u64;
    let mut multi_field_components = 0u64;
    for component in definition.components() {
        if component.binding.is_some() {
            continue;
        }
        dynamic_components = checked_add_metric(dynamic_components, 1, "dynamic_components")?;
        let field_count = metric_u64(component.fields.len(), "dynamic_fields")?;
        dynamic_fields = checked_add_metric(dynamic_fields, field_count, "dynamic_fields")?;
        if component.fields.len() >= 2 {
            multi_field_components =
                checked_add_metric(multi_field_components, 1, "candidates_upper_bound")?;
        }
    }
    let prototypes = metric_u64(definition.prototypes().count(), "prototypes")?;
    let rules = metric_u64(simulation.rules().len(), "rules")?;
    let dynamic_pairs = checked_pairs(dynamic_components, "dynamic_pairs")?;
    ensure_limit("dynamic_pairs", dynamic_pairs, limits.max_dynamic_pairs)?;

    let pair_prototype_checks =
        checked_mul_metric(dynamic_pairs, prototypes, "pair_prototype_checks")?;
    ensure_limit(
        "pair_prototype_checks",
        pair_prototype_checks,
        limits.max_pair_prototype_checks,
    )?;

    let pair_rule_checks = checked_mul_metric(dynamic_pairs, rules, "pair_rule_checks")?;
    ensure_limit(
        "pair_rule_checks",
        pair_rule_checks,
        limits.max_pair_rule_checks,
    )?;

    let rule_accesses_upper_bound = estimate_rule_accesses_upper_bound(simulation)?;
    ensure_limit(
        "rule_accesses_upper_bound",
        rule_accesses_upper_bound,
        limits.max_rule_accesses,
    )?;

    let field_rule_access_checks = checked_mul_metric(
        dynamic_fields,
        rule_accesses_upper_bound,
        "field_rule_access_checks",
    )?;
    ensure_limit(
        "field_rule_access_checks",
        field_rule_access_checks,
        limits.max_field_rule_access_checks,
    )?;

    let pair_rule_access_checks = checked_mul_metric(
        dynamic_pairs,
        rule_accesses_upper_bound,
        "pair_rule_access_checks",
    )?;
    ensure_limit(
        "pair_rule_access_checks",
        pair_rule_access_checks,
        limits.max_pair_rule_access_checks,
    )?;

    let rule_pairs = checked_pairs(rules, "rule_pairs")?;
    let rule_pair_checks = checked_mul_metric(
        rule_pairs,
        checked_add_metric(dynamic_pairs, 1, "rule_pair_checks")?,
        "rule_pair_checks",
    )?;
    ensure_limit(
        "rule_pair_checks",
        rule_pair_checks,
        limits.max_rule_pair_checks,
    )?;

    let candidates_upper_bound = checked_add_metric(
        dynamic_pairs,
        checked_mul_metric(2, multi_field_components, "candidates_upper_bound")?,
        "candidates_upper_bound",
    )?;
    ensure_limit(
        "candidates_upper_bound",
        candidates_upper_bound,
        limits.max_candidates,
    )?;

    let candidate_rule_access_checks = checked_mul_metric(
        candidates_upper_bound,
        rule_accesses_upper_bound,
        "candidate_rule_access_checks",
    )?;
    ensure_limit(
        "candidate_rule_access_checks",
        candidate_rule_access_checks,
        limits.max_candidate_rule_access_checks,
    )?;

    Ok(LayoutWorkEstimate {
        input_items,
        dynamic_components,
        dynamic_fields,
        prototypes,
        rules,
        dynamic_pairs,
        pair_prototype_checks,
        pair_rule_checks,
        rule_accesses_upper_bound,
        field_rule_access_checks,
        pair_rule_access_checks,
        rule_pairs,
        rule_pair_checks,
        candidates_upper_bound,
        candidate_rule_access_checks,
    })
}

/// 从上界统计每条规则的访问表项数；不构造访问表或克隆字符串。
fn estimate_rule_accesses_upper_bound(
    simulation: &CompiledSimulation,
) -> Result<u64, LayoutReportError> {
    let metric = "rule_accesses_upper_bound";
    let mut total = 0u64;
    for rule in simulation.rules().rules() {
        let mut per_rule = metric_u64(rule.query.all.len(), metric)?;
        for condition in &rule.when {
            match condition {
                ConditionPlan::Eq { left, right }
                | ConditionPlan::Lt { left, right }
                | ConditionPlan::Lte { left, right } => {
                    per_rule =
                        checked_add_metric(per_rule, expression_upper_operands(left), metric)?;
                    per_rule =
                        checked_add_metric(per_rule, expression_upper_operands(right), metric)?;
                }
            }
        }
        for action in &rule.actions {
            let upper = match action {
                // 写字段旧值读取 + target/step 表达式最多 2 个字段读取 + 延迟写/直接写。
                ActionPlan::StepTowardI32 { .. } => 5,
                ActionPlan::HostRequest { .. } => 1,
            };
            per_rule = checked_add_metric(per_rule, upper, metric)?;
        }
        total = checked_add_metric(total, per_rule, metric)?;
    }
    Ok(total)
}

fn expression_upper_operands(expression: &ValueExpr) -> u64 {
    match expression {
        ValueExpr::Field(_) => 1,
        ValueExpr::Const(_) => 0,
    }
}

fn metric_u64(value: usize, metric: &'static str) -> Result<u64, LayoutReportError> {
    u64::try_from(value).map_err(|_| LayoutReportError::WorkEstimateOverflow { metric })
}

fn checked_add_metric(a: u64, b: u64, metric: &'static str) -> Result<u64, LayoutReportError> {
    a.checked_add(b)
        .ok_or(LayoutReportError::WorkEstimateOverflow { metric })
}

fn checked_mul_metric(a: u64, b: u64, metric: &'static str) -> Result<u64, LayoutReportError> {
    a.checked_mul(b)
        .ok_or(LayoutReportError::WorkEstimateOverflow { metric })
}

fn checked_pairs(n: u64, metric: &'static str) -> Result<u64, LayoutReportError> {
    if n < 2 {
        return Ok(0);
    }
    let product = checked_mul_metric(n, n - 1, metric)?;
    Ok(product / 2)
}

fn ensure_limit(metric: &'static str, estimated: u64, limit: u64) -> Result<(), LayoutReportError> {
    if estimated > limit {
        Err(LayoutReportError::WorkLimitExceeded {
            metric,
            estimated,
            limit,
        })
    } else {
        Ok(())
    }
}

/// 有界读取并解析显式运行输入字节流；最多读取
/// [`MAX_LAYOUT_INPUT_BYTES`] 字节，超限即使还未解析也会立即拒绝。
pub fn read_layout_input_bounded(reader: impl std::io::Read) -> Result<LayoutRuntimeInput, String> {
    let mut bytes = Vec::new();
    let mut limited = std::io::Read::take(reader, MAX_LAYOUT_INPUT_BYTES.saturating_add(1));
    std::io::Read::read_to_end(&mut limited, &mut bytes)
        .map_err(|error| format!("读取布局运行输入失败: {error}"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_LAYOUT_INPUT_BYTES {
        return Err(format!(
            "布局运行输入超过有界读取上限 {MAX_LAYOUT_INPUT_BYTES} 字节，拒绝"
        ));
    }
    let source =
        String::from_utf8(bytes).map_err(|error| format!("布局运行输入不是合法 UTF-8: {error}"))?;
    serde_json::from_str::<LayoutRuntimeInput>(&source)
        .map_err(|error| format!("解析布局运行输入失败: {error}"))
}

/// 渲染确定性、可读的文本布局报告。
#[must_use]
pub fn render_layout_report(report: &LayoutReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "布局报告 schema={}", report.schema_version);
    let _ = writeln!(
        out,
        "执行模式: {}（仅报告；运行布局{}，权威身份未更改）",
        report.execution_mode.label(),
        if report.runtime_layout_changed {
            "已更改"
        } else {
            "未更改"
        }
    );
    let _ = writeln!(out, "权威身份字节数: {}", report.identity_bytes);
    match report.ticks_observed {
        Some(ticks) => {
            let _ = writeln!(out, "观察步数: {ticks}");
        }
        None => {
            let _ = writeln!(out, "观察步数: 未知");
        }
    }
    let threshold_suffix = if report.hot_threshold_is_default {
        "（默认）"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "热度阈值(总访问次数>=): {}{}",
        report.hot_threshold, threshold_suffix
    );
    let summary = &report.definition_summary;
    let _ = writeln!(
        out,
        "定义摘要: 组件={}（动态={} 原生={}） 原型={} 规则={} 视图={}",
        summary.components,
        summary.dynamic_components,
        summary.native_components,
        summary.prototypes,
        summary.rules,
        summary.views
    );
    render_limits_and_work(&mut out, report);
    render_components(&mut out, report);
    render_fields(&mut out, report);
    render_rule_accesses(&mut out, report);
    render_co_presence(&mut out, report);
    render_conflicts(&mut out, report);
    render_candidates(&mut out, report);
    render_unknowns(&mut out, report);
    out
}

fn render_limits_and_work(out: &mut String, report: &LayoutReport) {
    let limits = &report.limits;
    let work = &report.work_estimate;
    let _ = writeln!(out, "\n资源硬上限与 checked 预估工作量:");
    let _ = writeln!(
        out,
        "  硬上限: input_items<={} input_bytes<={} dynamic_pairs<={} pair_prototype_checks<={} pair_rule_checks<={} rule_accesses<={} field_rule_access_checks<={} pair_rule_access_checks<={} rule_pair_checks<={} candidates<={} candidate_rule_access_checks<={}",
        limits.max_input_items,
        limits.max_input_bytes,
        limits.max_dynamic_pairs,
        limits.max_pair_prototype_checks,
        limits.max_pair_rule_checks,
        limits.max_rule_accesses,
        limits.max_field_rule_access_checks,
        limits.max_pair_rule_access_checks,
        limits.max_rule_pair_checks,
        limits.max_candidates,
        limits.max_candidate_rule_access_checks
    );
    let _ = writeln!(
        out,
        "  预估: input_items={} dynamic_components={} dynamic_fields={} prototypes={} rules={} dynamic_pairs={} pair_prototype_checks={} pair_rule_checks={} rule_accesses_upper_bound={} field_rule_access_checks={} pair_rule_access_checks={} rule_pairs={} rule_pair_checks={} candidates_upper_bound={} candidate_rule_access_checks={}",
        work.input_items,
        work.dynamic_components,
        work.dynamic_fields,
        work.prototypes,
        work.rules,
        work.dynamic_pairs,
        work.pair_prototype_checks,
        work.pair_rule_checks,
        work.rule_accesses_upper_bound,
        work.field_rule_access_checks,
        work.pair_rule_access_checks,
        work.rule_pairs,
        work.rule_pair_checks,
        work.candidates_upper_bound,
        work.candidate_rule_access_checks
    );
}

fn render_components(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(
        out,
        "\n参考组件布局（reference：每逻辑组件一个物理组件，字段按 FieldId 升序）:"
    );
    if report.components.is_empty() {
        let _ = writeln!(out, "  无");
        return;
    }
    for component in &report.components {
        let _ = writeln!(
            out,
            "  {} type_id={} version={} storage={} persist={} access={} fields={} bytes={}",
            component.id,
            component.type_id,
            component.version,
            storage_label(component.storage),
            component.persist,
            access_label(component.access),
            component.field_count,
            component.reference_bytes
        );
        let _ = writeln!(out, "    layout={}", component.reference_layout);
    }
}

fn render_fields(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(out, "\n动态字段剖面（冷热 / 消费者 / 规则访问）:");
    if report.fields.is_empty() {
        let _ = writeln!(out, "  无");
        return;
    }
    for field in &report.fields {
        let observed = match (field.observed_reads, field.observed_writes) {
            (Some(reads), Some(writes)) => format!("reads={reads} writes={writes}"),
            _ => "未知".to_string(),
        };
        let consumers = join_labels(
            field
                .consumers
                .iter()
                .map(|consumer| consumer_label(*consumer)),
        );
        let _ = writeln!(
            out,
            "  {}.{} id={} type={} offset={} size={} hotness={} observed={}",
            field.component,
            field.field,
            field.field_id,
            value_type_label(field.value_type),
            field.offset,
            field.size,
            hotness_label(field.hotness),
            observed
        );
        let _ = writeln!(
            out,
            "    consumers=[{}] rule_reads=[{}] deferred_writes=[{}] direct_writes=[{}]",
            consumers,
            join_strings(&field.rule_reads),
            join_strings(&field.rule_deferred_writes),
            join_strings(&field.rule_direct_writes)
        );
    }
}

fn render_rule_accesses(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(
        out,
        "\n规则访问表（阶段 × 逻辑字段；要求存在/只读/延迟写/直接写/结构变更/事件分开）:"
    );
    if report.rule_accesses.is_empty() {
        let _ = writeln!(out, "  无");
    } else {
        for access in &report.rule_accesses {
            let suffix = access
                .detail
                .as_deref()
                .map(|detail| format!(" detail={detail}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  phase={} rule={} stage={} kind={} target={}{}",
                access.phase.name(),
                access.rule_id,
                stage_label(access.stage),
                access_kind_label(access.kind),
                access.target,
                suffix
            );
        }
    }
    if !report.rule_accesses.is_empty() {
        let has_structural = report
            .rule_accesses
            .iter()
            .any(|access| access.kind == RuleAccessKind::StructuralChange);
        if !has_structural {
            let _ = writeln!(
                out,
                "  说明: 当前规则计划没有结构变更动作；运行期独立增删见组件增删观测/未知标记。"
            );
        }
    }
}

fn render_co_presence(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(out, "\n同现 / 独立增删:");
    if report.component_mutations.is_empty() && report.co_presence.is_empty() {
        let _ = writeln!(out, "  无动态组件");
        return;
    }
    let _ = writeln!(out, "  组件增删观测:");
    if report.component_mutations.is_empty() {
        let _ = writeln!(out, "    无");
    } else {
        for mutation in &report.component_mutations {
            let status = match (mutation.adds, mutation.removes) {
                (Some(adds), Some(removes)) => format!("adds={adds} removes={removes}"),
                _ => "未知（未提供显式输入）".to_string(),
            };
            let _ = writeln!(out, "    {}: {}", mutation.component, status);
        }
    }
    let _ = writeln!(out, "  组件对:");
    if report.co_presence.is_empty() {
        let _ = writeln!(out, "    无");
        return;
    }
    for pair in &report.co_presence {
        let _ = writeln!(out, "    {} <-> {}", pair.a, pair.b);
        let _ = writeln!(
            out,
            "      原型: 同现=[{}] 仅{}={} 仅{}={}",
            join_strings(&pair.prototypes_both),
            pair.a,
            format_names(&pair.prototypes_only_a),
            pair.b,
            format_names(&pair.prototypes_only_b)
        );
        match &pair.runtime {
            Some(runtime) => {
                let _ = writeln!(
                    out,
                    "      运行观测: co_present={} only_a={} only_b={} independent_add_a={} independent_add_b={} independent_remove_a={} independent_remove_b={}",
                    runtime.co_present,
                    runtime.only_a,
                    runtime.only_b,
                    runtime.independent_add_a,
                    runtime.independent_add_b,
                    runtime.independent_remove_a,
                    runtime.independent_remove_b
                );
            }
            None => {
                let _ = writeln!(out, "      运行观测: 未知（未提供组件对显式输入）");
            }
        }
    }
}

fn render_conflicts(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(out, "\n基线读写冲突:");
    if report.baseline_read_write_conflicts.is_empty() {
        let _ = writeln!(out, "  无");
    } else {
        for conflict in &report.baseline_read_write_conflicts {
            render_conflict(out, "  ", conflict);
        }
    }
}

fn render_conflict(out: &mut String, indent: &str, conflict: &RuleConflict) {
    let _ = writeln!(
        out,
        "{}phase={} component={} {}[{}] <-> {}[{}]",
        indent,
        conflict.phase.name(),
        conflict.physical_component,
        conflict.rule_a,
        join_modes(&conflict.modes_a),
        conflict.rule_b,
        join_modes(&conflict.modes_b)
    );
}

fn render_candidates(out: &mut String, report: &LayoutReport) {
    let (total, denied, deferred) = report.candidate_counts();
    let _ = writeln!(
        out,
        "\n候选布局统计: 总计={total} 拒绝={denied} 仅报告未应用={deferred}"
    );
    if report.candidates.is_empty() {
        let _ = writeln!(out, "候选布局: 无");
        return;
    }
    let _ = writeln!(out, "候选布局:");
    for candidate in &report.candidates {
        let _ = writeln!(
            out,
            "  [{}] kind={} decision={} components=[{}]",
            candidate.id,
            candidate.kind.label(),
            candidate.decision.label(),
            join_strings(&candidate.components)
        );
        let _ = writeln!(
            out,
            "    影响规则=[{}]",
            join_strings(&candidate.affected_rules)
        );
        let _ = writeln!(
            out,
            "    热字段=[{}] 冷字段=[{}] 未知热字段=[{}]",
            join_field_refs(&candidate.hot_fields),
            join_field_refs(&candidate.cold_fields),
            join_field_refs(&candidate.unknown_hotness_fields)
        );
        let savings = &candidate.savings;
        let _ = writeln!(
            out,
            "    节省与代价: reference_bytes={} candidate_bytes={} bytes_delta={} physical_components={}->{}",
            savings.reference_bytes,
            savings.candidate_bytes,
            savings.bytes_delta,
            savings.physical_components_before,
            savings.physical_components_after
        );
        let _ = writeln!(
            out,
            "      hot_bytes={}->{} avoided_cold_bytes_per_hot_access={}",
            option_usize(savings.hot_bytes_before),
            option_usize(savings.hot_bytes_after),
            option_usize(savings.avoided_cold_bytes_per_hot_access)
        );
        let _ = writeln!(out, "    成本/代价:");
        render_list_items(out, "      ", &candidate.costs);
        let _ = writeln!(out, "    新增读写冲突: {}", candidate.added_conflicts.len());
        for conflict in &candidate.added_conflicts {
            render_conflict(out, "      ", conflict);
        }
        let _ = writeln!(out, "    拒绝原因:");
        render_list_items(out, "      ", &candidate.rejection_reasons);
        let _ = writeln!(out, "    未应用原因:");
        render_list_items(out, "      ", &candidate.deferral_reasons);
        let _ = writeln!(out, "    说明:");
        render_list_items(out, "      ", &candidate.notes);
    }
}

fn render_list_items(out: &mut String, indent: &str, items: &[String]) {
    if items.is_empty() {
        let _ = writeln!(out, "{indent}无");
        return;
    }
    for item in items {
        let _ = writeln!(out, "{indent}- {item}");
    }
}

fn render_unknowns(out: &mut String, report: &LayoutReport) {
    let _ = writeln!(out, "\n未知/未提供运行数据:");
    render_list_items(out, "  ", &report.unknown_runtime_data);
}

struct ValidatedInput {
    field_access: BTreeMap<(String, String), (u64, u64)>,
    mutations: BTreeMap<String, (u64, u64)>,
    pairs: BTreeMap<(String, String), PairRuntimeReport>,
}

fn validate_input(
    simulation: &CompiledSimulation,
    input: &LayoutRuntimeInput,
) -> Result<ValidatedInput, LayoutReportError> {
    let definition = simulation.definition();
    let mut field_access = BTreeMap::new();
    for observation in &input.field_accesses {
        let component = require_dynamic_component(definition, &observation.component)?;
        if !component.fields.contains_key(&observation.field) {
            return Err(LayoutReportError::UnknownField {
                component: component.id.clone(),
                field: observation.field.clone(),
            });
        }
        let key = (component.id.clone(), observation.field.clone());
        if field_access
            .insert(key, (observation.reads, observation.writes))
            .is_some()
        {
            return Err(LayoutReportError::DuplicateFieldObservation {
                component: component.id.clone(),
                field: observation.field.clone(),
            });
        }
    }
    let mut mutations = BTreeMap::new();
    for observation in &input.component_mutations {
        let component = require_dynamic_component(definition, &observation.component)?;
        if mutations
            .insert(
                component.id.clone(),
                (observation.adds, observation.removes),
            )
            .is_some()
        {
            return Err(LayoutReportError::DuplicateComponentMutation(
                component.id.clone(),
            ));
        }
    }
    let mut pairs = BTreeMap::new();
    for observation in &input.component_pairs {
        if observation.a == observation.b {
            return Err(LayoutReportError::InvalidPair {
                a: observation.a.clone(),
                b: observation.b.clone(),
            });
        }
        let a = require_dynamic_component(definition, &observation.a)?;
        let b = require_dynamic_component(definition, &observation.b)?;
        let (first, second, runtime) = canonical_pair(observation, a, b);
        let key = (first.id.clone(), second.id.clone());
        if pairs.insert(key, runtime).is_some() {
            return Err(LayoutReportError::DuplicatePairObservation {
                a: first.id.clone(),
                b: second.id.clone(),
            });
        }
    }
    Ok(ValidatedInput {
        field_access,
        mutations,
        pairs,
    })
}

fn require_dynamic_component<'a>(
    definition: &'a crate::definition::FrozenDefinition,
    id: &str,
) -> Result<&'a ComponentDefinition, LayoutReportError> {
    let component = definition
        .component(id)
        .ok_or_else(|| LayoutReportError::UnknownComponent(id.to_string()))?;
    if component.binding.is_some() {
        return Err(LayoutReportError::NonDynamicComponent(id.to_string()));
    }
    Ok(component)
}

fn canonical_pair<'a>(
    observation: &ComponentPairObservation,
    a: &'a ComponentDefinition,
    b: &'a ComponentDefinition,
) -> (
    &'a ComponentDefinition,
    &'a ComponentDefinition,
    PairRuntimeReport,
) {
    let a_key = (a.type_id, a.id.as_str());
    let b_key = (b.type_id, b.id.as_str());
    if a_key <= b_key {
        (
            a,
            b,
            PairRuntimeReport {
                co_present: observation.co_present,
                only_a: observation.only_a,
                only_b: observation.only_b,
                independent_add_a: observation.independent_add_a,
                independent_add_b: observation.independent_add_b,
                independent_remove_a: observation.independent_remove_a,
                independent_remove_b: observation.independent_remove_b,
            },
        )
    } else {
        (
            b,
            a,
            PairRuntimeReport {
                co_present: observation.co_present,
                only_a: observation.only_b,
                only_b: observation.only_a,
                independent_add_a: observation.independent_add_b,
                independent_add_b: observation.independent_add_a,
                independent_remove_a: observation.independent_remove_b,
                independent_remove_b: observation.independent_remove_a,
            },
        )
    }
}

fn sorted_dynamic_components(
    definition: &crate::definition::FrozenDefinition,
) -> Vec<&ComponentDefinition> {
    let mut components: Vec<_> = definition
        .components()
        .filter(|component| component.binding.is_none())
        .collect();
    components.sort_by(|a, b| (a.type_id, a.id.as_str()).cmp(&(b.type_id, b.id.as_str())));
    components
}

fn storage_kind(component: &ComponentDefinition) -> ComponentStorageKind {
    match &component.binding {
        None => ComponentStorageKind::Dynamic,
        Some(binding) if binding.name == STABLE_ENTITY_ID_BINDING => {
            ComponentStorageKind::NativeIdentity
        }
        Some(_) => ComponentStorageKind::Native,
    }
}

fn build_component_summaries(
    definition: &crate::definition::FrozenDefinition,
) -> Vec<ComponentLayoutSummary> {
    let mut components: Vec<_> = definition.components().collect();
    components.sort_by(|a, b| (a.type_id, a.id.as_str()).cmp(&(b.type_id, b.id.as_str())));
    let mut summaries = Vec::with_capacity(components.len());
    for component in components {
        let storage = storage_kind(component);
        let (reference_bytes, reference_layout) = if storage == ComponentStorageKind::Dynamic {
            let mut fields: Vec<_> = component.fields.values().collect();
            fields.sort_by_key(|field| field.id);
            let mut offset = 0usize;
            let mut parts = Vec::with_capacity(fields.len());
            for field in fields {
                let size = field_size(field.value_type);
                parts.push(format!(
                    "#{}:{}:{}@{}:{}",
                    field.id.get(),
                    field.name,
                    value_type_label(field.value_type),
                    offset,
                    size
                ));
                offset += size;
            }
            let layout = if parts.is_empty() {
                "无字段".to_string()
            } else {
                parts.join(", ")
            };
            (offset, layout)
        } else {
            (
                0,
                if storage == ComponentStorageKind::NativeIdentity {
                    "原生身份绑定（无动态字节布局）".to_string()
                } else {
                    "原生只读绑定（无动态字节布局）".to_string()
                },
            )
        };
        summaries.push(ComponentLayoutSummary {
            id: component.id.clone(),
            type_id: component.type_id.get(),
            version: component.version,
            storage,
            persist: component.persist,
            access: component.access,
            field_count: component.fields.len(),
            reference_bytes,
            reference_layout,
        });
    }
    summaries
}

fn build_field_profiles(
    simulation: &CompiledSimulation,
    dynamic_components: &[&ComponentDefinition],
    field_access: &BTreeMap<(String, String), (u64, u64)>,
    rule_accesses: &[RuleAccess],
    hot_threshold: u64,
) -> Vec<FieldLayoutProfile> {
    let mut profiles = Vec::new();
    for component in dynamic_components {
        let mut fields: Vec<_> = component.fields.values().collect();
        fields.sort_by_key(|field| field.id);
        let mut offset = 0usize;
        for field in fields {
            let size = field_size(field.value_type);
            let observed = field_access.get(&(component.id.clone(), field.name.clone()));
            let hotness = match observed {
                Some((reads, writes)) => {
                    if reads.saturating_add(*writes) >= hot_threshold {
                        Hotness::Hot
                    } else {
                        Hotness::Cold
                    }
                }
                None => Hotness::Unknown,
            };
            let mut read_rules = BTreeSet::new();
            let mut deferred_rules = BTreeSet::new();
            let mut direct_rules = BTreeSet::new();
            for access in rule_accesses {
                if access.component.as_deref() != Some(component.id.as_str())
                    || access.field.as_deref() != Some(field.name.as_str())
                {
                    continue;
                }
                match access.kind {
                    RuleAccessKind::Read => {
                        read_rules.insert(access.rule_id.clone());
                    }
                    RuleAccessKind::DeferredWrite => {
                        deferred_rules.insert(access.rule_id.clone());
                    }
                    RuleAccessKind::DirectWrite => {
                        direct_rules.insert(access.rule_id.clone());
                    }
                    RuleAccessKind::Required
                    | RuleAccessKind::StructuralChange
                    | RuleAccessKind::Event => {}
                }
            }
            profiles.push(FieldLayoutProfile {
                component: component.id.clone(),
                field: field.name.clone(),
                field_id: field.id.get(),
                value_type: field.value_type,
                offset,
                size,
                hotness,
                observed_reads: observed.map(|(reads, _)| *reads),
                observed_writes: observed.map(|(_, writes)| *writes),
                consumers: field_consumers(simulation, component, &field.name),
                rule_reads: read_rules.into_iter().collect(),
                rule_deferred_writes: deferred_rules.into_iter().collect(),
                rule_direct_writes: direct_rules.into_iter().collect(),
            });
            offset += size;
        }
    }
    profiles
}

fn field_consumers(
    simulation: &CompiledSimulation,
    component: &ComponentDefinition,
    field_name: &str,
) -> Vec<FieldConsumer> {
    let mut consumers = BTreeSet::new();
    if component.persist {
        consumers.insert(FieldConsumer::Persist);
    }
    if let Some(view) = simulation.views().view(&component.id) {
        if let Some(replication) = &view.replication {
            if replication
                .fields
                .iter()
                .any(|field| field.name == field_name)
            {
                consumers.insert(FieldConsumer::Replication);
            }
        }
        if let Some(presentation) = &view.presentation {
            if presentation
                .fields
                .iter()
                .any(|field| field.source == field_name)
            {
                consumers.insert(FieldConsumer::Presentation);
            }
        }
    }
    consumers.into_iter().collect()
}

fn collect_rule_accesses(simulation: &CompiledSimulation) -> Vec<RuleAccess> {
    let mut accesses = BTreeSet::new();
    for rule in simulation.rules().rules() {
        for required in &rule.query.all {
            accesses.insert(RuleAccess {
                phase: rule.phase,
                rule_id: rule.id.clone(),
                stage: RuleAccessStage::Observe,
                kind: RuleAccessKind::Required,
                target: required.id.clone(),
                component: Some(required.id.clone()),
                field: None,
                detail: None,
            });
        }
        let mut read_fields = BTreeSet::new();
        for condition in &rule.when {
            match condition {
                ConditionPlan::Eq { left, right }
                | ConditionPlan::Lt { left, right }
                | ConditionPlan::Lte { left, right } => {
                    collect_expr_reads(left, &mut read_fields);
                    collect_expr_reads(right, &mut read_fields);
                }
            }
        }
        for action in &rule.actions {
            match action {
                ActionPlan::StepTowardI32 {
                    write,
                    target,
                    step,
                } => {
                    // 求值读取旧值；RuleReadQuery 同样把写入字段纳入观察读取集合。
                    read_fields.insert(FieldRef::new(&write.component, &write.field));
                    collect_expr_reads(target, &mut read_fields);
                    collect_expr_reads(step, &mut read_fields);
                    for (stage, kind) in [
                        (RuleAccessStage::Evaluate, RuleAccessKind::DeferredWrite),
                        (RuleAccessStage::Commit, RuleAccessKind::DirectWrite),
                    ] {
                        let target = format!("{}.{}", write.component, write.field);
                        accesses.insert(RuleAccess {
                            phase: rule.phase,
                            rule_id: rule.id.clone(),
                            stage,
                            kind,
                            target,
                            component: Some(write.component.clone()),
                            field: Some(write.field.clone()),
                            detail: None,
                        });
                    }
                }
                ActionPlan::HostRequest {
                    op,
                    version,
                    rule_id,
                    phase,
                    argument,
                } => {
                    accesses.insert(RuleAccess {
                        phase: rule.phase,
                        rule_id: rule.id.clone(),
                        stage: RuleAccessStage::Commit,
                        kind: RuleAccessKind::Event,
                        target: format!("request:{op}"),
                        component: None,
                        field: None,
                        detail: Some(format!(
                            "version={version} rule={rule_id} phase={} argument={}",
                            phase.name(),
                            host_argument_label(*argument)
                        )),
                    });
                }
            }
        }
        for field in read_fields {
            accesses.insert(RuleAccess {
                phase: rule.phase,
                rule_id: rule.id.clone(),
                stage: RuleAccessStage::Observe,
                kind: RuleAccessKind::Read,
                target: format!("{}.{}", field.component, field.field),
                component: Some(field.component.clone()),
                field: Some(field.field.clone()),
                detail: None,
            });
        }
    }
    accesses.into_iter().collect()
}

fn collect_expr_reads(expression: &ValueExpr, fields: &mut BTreeSet<FieldRef>) {
    if let ValueExpr::Field(address) = expression {
        fields.insert(FieldRef::new(&address.component, &address.field));
    }
}

fn host_argument_label(argument: HostRequestArgument) -> String {
    match argument {
        HostRequestArgument::None => "none".to_string(),
        HostRequestArgument::PositiveI32(value) => format!("positive_i32({value})"),
    }
}

fn build_pair_reports(
    simulation: &CompiledSimulation,
    dynamic_components: &[&ComponentDefinition],
    runtime_pairs: &BTreeMap<(String, String), PairRuntimeReport>,
) -> Vec<ComponentPairReport> {
    let mut pairs = Vec::new();
    for (index, a) in dynamic_components.iter().enumerate() {
        for b in dynamic_components.iter().skip(index + 1) {
            let mut both = Vec::new();
            let mut only_a = Vec::new();
            let mut only_b = Vec::new();
            for prototype in simulation.definition().prototypes() {
                let has_a = prototype.components.contains_key(&a.id);
                let has_b = prototype.components.contains_key(&b.id);
                match (has_a, has_b) {
                    (true, true) => both.push(prototype.id.clone()),
                    (true, false) => only_a.push(prototype.id.clone()),
                    (false, true) => only_b.push(prototype.id.clone()),
                    (false, false) => {}
                }
            }
            let runtime = runtime_pairs.get(&(a.id.clone(), b.id.clone())).cloned();
            pairs.push(ComponentPairReport {
                a: a.id.clone(),
                b: b.id.clone(),
                prototypes_both: both,
                prototypes_only_a: only_a,
                prototypes_only_b: only_b,
                runtime,
            });
        }
    }
    pairs
}

fn build_component_mutation_reports(
    dynamic_components: &[&ComponentDefinition],
    mutations: &BTreeMap<String, (u64, u64)>,
) -> Vec<ComponentMutationReport> {
    dynamic_components
        .iter()
        .map(|component| {
            let observed = mutations.get(&component.id);
            ComponentMutationReport {
                component: component.id.clone(),
                adds: observed.map(|(adds, _)| *adds),
                removes: observed.map(|(_, removes)| *removes),
            }
        })
        .collect()
}

fn collect_unknown_runtime_data(
    input: &LayoutRuntimeInput,
    dynamic_components: &[&ComponentDefinition],
    validated: &ValidatedInput,
    fields: &[FieldLayoutProfile],
    pairs: &[ComponentPairReport],
) -> Vec<String> {
    let mut unknown = BTreeSet::new();
    if input.ticks_observed.is_none() {
        unknown.insert("观察步数 ticks_observed: 未知".to_string());
    }
    for component in dynamic_components {
        if !validated.mutations.contains_key(&component.id) {
            unknown.insert(format!("组件运行增删观测 {}: 未知", component.id));
        }
    }
    for field in fields {
        if field.hotness == Hotness::Unknown {
            unknown.insert(format!(
                "字段运行访问热度 {}: 未知",
                FieldRef::new(&field.component, &field.field)
            ));
        }
    }
    for pair in pairs {
        if pair.runtime.is_none() {
            unknown.insert(format!(
                "组件对运行同现/独立增删 {} <-> {}: 未知",
                pair.a, pair.b
            ));
        }
    }
    if !dynamic_components.is_empty() {
        unknown.insert(
            "定义外宿主原生系统/回滚等逐字段读取频次: 未知（仅能计入显式 field_accesses 总计数；存档/复制/表现按定义消费者列出）"
                .to_string(),
        );
    }
    unknown.into_iter().collect()
}

fn collect_rule_conflicts(
    rule_accesses: &[RuleAccess],
    merge: Option<(&str, &str)>,
) -> Vec<RuleConflict> {
    let mut per_rule: BTreeMap<(RulePhase, String), BTreeMap<String, BTreeSet<RuleAccessMode>>> =
        BTreeMap::new();
    for access in rule_accesses {
        let Some(mode) = access_mode(access.kind) else {
            continue;
        };
        let Some(component) = access.component.as_deref() else {
            continue;
        };
        let physical = match merge {
            Some((a, b)) if component == a || component == b => format!("{a}+{b}"),
            _ => component.to_string(),
        };
        per_rule
            .entry((access.phase, access.rule_id.clone()))
            .or_default()
            .entry(physical)
            .or_default()
            .insert(mode);
    }
    let mut rules_by_phase: BTreeMap<RulePhase, Vec<String>> = BTreeMap::new();
    for (phase, rule_id) in per_rule.keys() {
        rules_by_phase
            .entry(*phase)
            .or_default()
            .push(rule_id.clone());
    }
    let mut conflicts = Vec::new();
    for (phase, rules) in rules_by_phase {
        for i in 0..rules.len() {
            for j in (i + 1)..rules.len() {
                let rule_a = &rules[i];
                let rule_b = &rules[j];
                let Some(components_a) = per_rule.get(&(phase, rule_a.clone())) else {
                    continue;
                };
                let Some(components_b) = per_rule.get(&(phase, rule_b.clone())) else {
                    continue;
                };
                for (component, modes_a) in components_a {
                    let Some(modes_b) = components_b.get(component) else {
                        continue;
                    };
                    if is_write_set(modes_a) || is_write_set(modes_b) {
                        conflicts.push(RuleConflict {
                            phase,
                            physical_component: component.clone(),
                            rule_a: rule_a.clone(),
                            modes_a: modes_a.iter().copied().collect(),
                            rule_b: rule_b.clone(),
                            modes_b: modes_b.iter().copied().collect(),
                        });
                    }
                }
            }
        }
    }
    conflicts.sort();
    conflicts
}

fn access_mode(kind: RuleAccessKind) -> Option<RuleAccessMode> {
    match kind {
        RuleAccessKind::Read => Some(RuleAccessMode::Read),
        RuleAccessKind::DeferredWrite => Some(RuleAccessMode::DeferredWrite),
        RuleAccessKind::DirectWrite => Some(RuleAccessMode::DirectWrite),
        RuleAccessKind::Required | RuleAccessKind::StructuralChange | RuleAccessKind::Event => None,
    }
}

fn is_write_set(modes: &BTreeSet<RuleAccessMode>) -> bool {
    modes.iter().any(|mode| {
        matches!(
            mode,
            RuleAccessMode::DeferredWrite | RuleAccessMode::DirectWrite
        )
    })
}

struct CandidateContext<'a> {
    simulation: &'a CompiledSimulation,
    dynamic_components: &'a [&'a ComponentDefinition],
    fields: &'a [FieldLayoutProfile],
    rule_accesses: &'a [RuleAccess],
    baseline_conflicts: &'a [RuleConflict],
    co_presence: &'a [ComponentPairReport],
}

fn build_candidates(context: &CandidateContext<'_>) -> Vec<LayoutCandidate> {
    let mut candidates = Vec::new();
    for component in context.dynamic_components {
        if component.fields.len() < 2 {
            continue;
        }
        let component_fields: Vec<&FieldLayoutProfile> = context
            .fields
            .iter()
            .filter(|field| field.component == component.id)
            .collect();
        candidates.push(field_reorder_candidate(
            component,
            &component_fields,
            context,
        ));
        candidates.push(hot_cold_split_candidate(
            component,
            &component_fields,
            context,
        ));
    }
    for pair in context.co_presence {
        candidates.push(component_merge_candidate(pair, context));
    }
    candidates.sort_by(|a, b| (a.kind, a.id.as_str()).cmp(&(b.kind, b.id.as_str())));
    candidates
}

fn field_reorder_candidate(
    component: &ComponentDefinition,
    fields: &[&FieldLayoutProfile],
    context: &CandidateContext<'_>,
) -> LayoutCandidate {
    let (hot_refs, cold_refs, unknown_refs) = classify_fields(fields);
    let reference_bytes = fields.iter().map(|field| field.size).sum();
    let hot_bytes: usize = fields
        .iter()
        .filter(|field| field.hotness == Hotness::Hot)
        .map(|field| field.size)
        .sum();
    let savings = LayoutSavings {
        reference_bytes,
        candidate_bytes: reference_bytes,
        bytes_delta: 0,
        physical_components_before: 1,
        physical_components_after: 1,
        hot_bytes_before: unknown_refs.is_empty().then_some(hot_bytes),
        hot_bytes_after: unknown_refs.is_empty().then_some(hot_bytes),
        avoided_cold_bytes_per_hot_access: None,
    };
    let mut costs = BTreeSet::new();
    costs.insert("物理描述符/布局键包含字段次序，变更后需在加载边界重建绑定".to_string());
    costs.insert("字段偏移变化，需复核字段编解码与脏字段掩码".to_string());
    costs.insert(
        "参考布局对齐 1，无填充字节可省；热字段相邻仅可能改善缓存局部性，需基准验证".to_string(),
    );
    let mut rejection_reasons = Vec::new();
    let mut notes = Vec::new();
    if !unknown_refs.is_empty() {
        rejection_reasons.push(format!(
            "字段运行热度未知，无法判断冷热顺序: {}",
            join_field_refs(&unknown_refs)
        ));
    } else if hot_refs.is_empty() {
        rejection_reasons.push("全部字段均为冷字段，没有可前置的热字段".to_string());
    } else {
        let current_order: Vec<u32> = fields.iter().map(|field| field.field_id).collect();
        let mut proposed: Vec<&FieldLayoutProfile> = fields.to_vec();
        proposed.sort_by_key(|field| (field.hotness != Hotness::Hot, field.field_id));
        let proposed_order: Vec<u32> = proposed.iter().map(|field| field.field_id).collect();
        if proposed_order == current_order {
            rejection_reasons.push("当前 FieldId 顺序已使热字段优先排列，无需重排".to_string());
        } else {
            notes.push(format!(
                "建议字段顺序: {}",
                proposed
                    .iter()
                    .map(|field| format!("#{}:{}", field.field_id, field.field))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let mut decision = CandidateDecision::EligibleNotApplied;
    if !rejection_reasons.is_empty() {
        decision = CandidateDecision::Rejected;
    }
    LayoutCandidate {
        id: format!("field_reorder:{}", component.id),
        kind: LayoutCandidateKind::FieldReorder,
        components: vec![component.id.clone()],
        affected_rules: affected_rules(context.rule_accesses, std::slice::from_ref(&component.id)),
        hot_fields: hot_refs,
        cold_fields: cold_refs,
        unknown_hotness_fields: unknown_refs,
        added_conflicts: Vec::new(),
        savings,
        costs: costs.into_iter().collect(),
        decision,
        rejection_reasons,
        deferral_reasons: standard_deferral_reasons(decision),
        notes,
    }
}

fn hot_cold_split_candidate(
    component: &ComponentDefinition,
    fields: &[&FieldLayoutProfile],
    context: &CandidateContext<'_>,
) -> LayoutCandidate {
    let (hot_refs, cold_refs, unknown_refs) = classify_fields(fields);
    let reference_bytes: usize = fields.iter().map(|field| field.size).sum();
    let hot_bytes: usize = fields
        .iter()
        .filter(|field| field.hotness == Hotness::Hot)
        .map(|field| field.size)
        .sum();
    let cold_bytes: usize = fields
        .iter()
        .filter(|field| field.hotness == Hotness::Cold)
        .map(|field| field.size)
        .sum();
    let known = unknown_refs.is_empty();
    let savings = LayoutSavings {
        reference_bytes,
        candidate_bytes: reference_bytes,
        bytes_delta: 0,
        physical_components_before: 1,
        physical_components_after: 2,
        hot_bytes_before: known.then_some(reference_bytes),
        hot_bytes_after: known.then_some(hot_bytes),
        avoided_cold_bytes_per_hot_access: known.then_some(cold_bytes),
    };
    let mut costs = BTreeSet::new();
    costs.insert(
        "逻辑组件拆为冷热两个物理组件，增加注册、Archetype、存在性与变化追踪开销".to_string(),
    );
    costs.insert(
        "必须保证逻辑组件整体增删、初始化与回滚原子性；当前未提供原子拆分提交路径".to_string(),
    );
    costs.insert("物理描述符/布局键变化，需在加载边界重建绑定".to_string());
    costs.insert("热路径收益（冷字节规避）需经基准验证".to_string());
    costs.insert("逻辑变化检测仍需按字段掩码独立维护，物理组件 Changed 仅可粗筛".to_string());
    let mut rejection_reasons = Vec::new();
    if !unknown_refs.is_empty() {
        rejection_reasons.push(format!(
            "字段运行热度未知，无法识别冷热字段: {}",
            join_field_refs(&unknown_refs)
        ));
    }
    if hot_refs.is_empty() {
        rejection_reasons.push("没有热字段，无法冷热分离".to_string());
    }
    if cold_refs.is_empty() && known {
        rejection_reasons.push("没有冷字段，无法冷热分离".to_string());
    }
    if known && !hot_refs.is_empty() && !cold_refs.is_empty() {
        rejection_reasons
            .push("无法保证逻辑组件整体增删、初始化与回滚原子性（拆分未接入运行布局）".to_string());
    }
    let decision = if rejection_reasons.is_empty() {
        CandidateDecision::EligibleNotApplied
    } else {
        CandidateDecision::Rejected
    };
    let mut notes = Vec::new();
    if known {
        notes.push(format!(
            "热字段字节={} 冷字段字节={} 总字节={}（拆分不减少总载荷，仅减少热访问触及字节）",
            hot_bytes, cold_bytes, reference_bytes
        ));
    }
    LayoutCandidate {
        id: format!("hot_cold_split:{}", component.id),
        kind: LayoutCandidateKind::HotColdSplit,
        components: vec![component.id.clone()],
        affected_rules: affected_rules(context.rule_accesses, std::slice::from_ref(&component.id)),
        hot_fields: hot_refs,
        cold_fields: cold_refs,
        unknown_hotness_fields: unknown_refs,
        added_conflicts: Vec::new(),
        savings,
        costs: costs.into_iter().collect(),
        decision,
        rejection_reasons,
        deferral_reasons: standard_deferral_reasons(decision),
        notes,
    }
}

fn component_merge_candidate(
    pair: &ComponentPairReport,
    context: &CandidateContext<'_>,
) -> LayoutCandidate {
    let definition = context.simulation.definition();
    let component_a = definition
        .component(&pair.a)
        .expect("动态组件对来自冻结定义");
    let component_b = definition
        .component(&pair.b)
        .expect("动态组件对来自冻结定义");
    let size_a: usize = component_a
        .fields
        .values()
        .map(|field| field_size(field.value_type))
        .sum();
    let size_b: usize = component_b
        .fields
        .values()
        .map(|field| field_size(field.value_type))
        .sum();
    let total = size_a + size_b;
    let savings = LayoutSavings {
        reference_bytes: total,
        candidate_bytes: total,
        bytes_delta: 0,
        physical_components_before: 2,
        physical_components_after: 1,
        hot_bytes_before: None,
        hot_bytes_after: None,
        avoided_cold_bytes_per_hot_access: None,
    };
    let mut costs = BTreeSet::new();
    costs.insert(
        "两个逻辑组件合并为一个物理组件，不同字段的写入会竞争同一 Bevy 组件访问权".to_string(),
    );
    costs.insert("字段 ID 可能在两个组件间重复，需建立组合字段映射与偏移规划".to_string());
    costs.insert("必须保证所有合法原型、生成、增删与迁移路径同生共灭".to_string());
    costs.insert("逻辑组件整体存在性与查询缺席语义改变，需复核所有查询与消费者".to_string());
    costs.insert("物理描述符/布局键变化，需在加载边界重建绑定".to_string());
    costs.insert("存档/复制/表现按逻辑字段 ID 的快照需回归验证".to_string());
    costs.insert("参考布局对齐 1 无填充可省；合并主要减少物理组件/描述符数量而非字节".to_string());
    let mut rejection_reasons = Vec::new();
    let mut notes = Vec::new();
    collect_merge_prototype_reasons(pair, &mut rejection_reasons);
    collect_merge_query_reasons(pair, context.simulation, &mut rejection_reasons);
    collect_merge_runtime_reasons(pair, &mut rejection_reasons, &mut notes);
    rejection_reasons.push(
        "无法由定义证明所有合法原型/生成/增删/迁移路径同生共灭（动态 API 允许独立增删，观测样本不构成保证）"
            .to_string(),
    );
    let post_conflicts = collect_rule_conflicts(
        context.rule_accesses,
        Some((pair.a.as_str(), pair.b.as_str())),
    );
    let baseline_keys: BTreeSet<_> = context
        .baseline_conflicts
        .iter()
        .map(conflict_key)
        .collect();
    let added_conflicts: Vec<_> = post_conflicts
        .into_iter()
        .filter(|conflict| !baseline_keys.contains(&conflict_key(conflict)))
        .collect();
    if !added_conflicts.is_empty() {
        rejection_reasons.push(format!(
            "合并显著扩大/新增读写冲突 {} 条",
            added_conflicts.len()
        ));
    }
    let decision = CandidateDecision::Rejected;
    let mut components = vec![pair.a.clone(), pair.b.clone()];
    components.sort();
    notes.push(format!(
        "参考字节: {}({}) + {}({}) = {}；物理组件 2 -> 1",
        pair.a, size_a, pair.b, size_b, total
    ));
    LayoutCandidate {
        id: format!("component_merge:{}+{}", pair.a, pair.b),
        kind: LayoutCandidateKind::ComponentMerge,
        components,
        affected_rules: affected_rules(context.rule_accesses, &[pair.a.clone(), pair.b.clone()]),
        hot_fields: Vec::new(),
        cold_fields: Vec::new(),
        unknown_hotness_fields: Vec::new(),
        added_conflicts,
        savings,
        costs: costs.into_iter().collect(),
        decision,
        rejection_reasons,
        deferral_reasons: standard_deferral_reasons(decision),
        notes,
    }
}

fn collect_merge_prototype_reasons(pair: &ComponentPairReport, reasons: &mut Vec<String>) {
    if pair.prototypes_both.is_empty() {
        reasons.push(format!(
            "没有原型同时声明 {} 与 {}，无法证明同现",
            pair.a, pair.b
        ));
    }
    if !pair.prototypes_only_a.is_empty() {
        reasons.push(format!(
            "原型 [{}] 仅包含 {}，存在独立存在证据",
            join_strings(&pair.prototypes_only_a),
            pair.a
        ));
    }
    if !pair.prototypes_only_b.is_empty() {
        reasons.push(format!(
            "原型 [{}] 仅包含 {}，存在独立存在证据",
            join_strings(&pair.prototypes_only_b),
            pair.b
        ));
    }
}

fn collect_merge_query_reasons(
    pair: &ComponentPairReport,
    simulation: &CompiledSimulation,
    reasons: &mut Vec<String>,
) {
    let mut distinguished = Vec::new();
    for rule in simulation.rules().rules() {
        let has_a = rule.query.all.iter().any(|item| item.id == pair.a);
        let has_b = rule.query.all.iter().any(|item| item.id == pair.b);
        if has_a != has_b {
            let present = if has_a { &pair.a } else { &pair.b };
            distinguished.push(format!("{}（仅要求 {}）", rule.id, present));
        }
    }
    if !distinguished.is_empty() {
        reasons.push(format!(
            "查询需区分缺席: 规则 [{}]",
            distinguished.join(", ")
        ));
    }
}

fn collect_merge_runtime_reasons(
    pair: &ComponentPairReport,
    reasons: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    match &pair.runtime {
        None => reasons.push("运行期同现/独立增删观测未知（未提供组件对显式输入）".to_string()),
        Some(runtime) => {
            if runtime.only_a > 0 || runtime.only_b > 0 {
                reasons.push(format!(
                    "运行观测存在单边存在: only_a={} only_b={}",
                    runtime.only_a, runtime.only_b
                ));
            }
            let independent = [
                ("independent_add_a", runtime.independent_add_a),
                ("independent_add_b", runtime.independent_add_b),
                ("independent_remove_a", runtime.independent_remove_a),
                ("independent_remove_b", runtime.independent_remove_b),
            ];
            if independent.iter().any(|(_, count)| *count > 0) {
                reasons.push(format!(
                    "运行观测到独立增删: {}",
                    independent
                        .iter()
                        .map(|(name, count)| format!("{name}={count}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
            if runtime.co_present == 0 {
                reasons.push("运行观测 co_present=0，缺少同现样本证据".to_string());
            } else {
                notes.push(format!(
                    "运行观测 co_present={}，未记录单边存在/独立增删（样本仍不能证明所有合法路径）",
                    runtime.co_present
                ));
            }
        }
    }
}

fn conflict_key(
    conflict: &RuleConflict,
) -> (
    RulePhase,
    String,
    Vec<RuleAccessMode>,
    String,
    Vec<RuleAccessMode>,
) {
    (
        conflict.phase,
        conflict.rule_a.clone(),
        conflict.modes_a.clone(),
        conflict.rule_b.clone(),
        conflict.modes_b.clone(),
    )
}

fn classify_fields(
    fields: &[&FieldLayoutProfile],
) -> (Vec<FieldRef>, Vec<FieldRef>, Vec<FieldRef>) {
    let mut hot = Vec::new();
    let mut cold = Vec::new();
    let mut unknown = Vec::new();
    for field in fields {
        let reference = FieldRef::new(&field.component, &field.field);
        match field.hotness {
            Hotness::Hot => hot.push(reference),
            Hotness::Cold => cold.push(reference),
            Hotness::Unknown => unknown.push(reference),
        }
    }
    (hot, cold, unknown)
}

fn affected_rules(rule_accesses: &[RuleAccess], components: &[String]) -> Vec<String> {
    let mut rules = BTreeSet::new();
    for access in rule_accesses {
        let Some(component) = access.component.as_deref() else {
            continue;
        };
        if components.iter().any(|candidate| candidate == component) {
            rules.insert(access.rule_id.clone());
        }
    }
    rules.into_iter().collect()
}

fn standard_deferral_reasons(decision: CandidateDecision) -> Vec<String> {
    let mut reasons = vec!["执行模式固定为 reference，仅输出报告，不更改运行布局".to_string()];
    if decision == CandidateDecision::EligibleNotApplied {
        reasons.push("缺少等价性对照与基准放行数据（RFC §14.2）".to_string());
    }
    reasons
}

fn field_size(value_type: ValueType) -> usize {
    match value_type {
        ValueType::I32 => 4,
        ValueType::Bool => 1,
        ValueType::StableEntityId => 0,
    }
}

fn value_type_label(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::I32 => "i32",
        ValueType::Bool => "bool",
        ValueType::StableEntityId => "StableEntityId",
    }
}

fn storage_label(storage: ComponentStorageKind) -> &'static str {
    match storage {
        ComponentStorageKind::Dynamic => "dynamic",
        ComponentStorageKind::NativeIdentity => "native_identity",
        ComponentStorageKind::Native => "native",
    }
}

fn access_label(access: Access) -> &'static str {
    match access {
        Access::ReadWrite => "read_write",
        Access::ReadOnly => "read_only",
    }
}

fn hotness_label(hotness: Hotness) -> &'static str {
    match hotness {
        Hotness::Hot => "hot(热)",
        Hotness::Cold => "cold(冷)",
        Hotness::Unknown => "unknown(未知)",
    }
}

fn consumer_label(consumer: FieldConsumer) -> &'static str {
    match consumer {
        FieldConsumer::Persist => "persist(存档)",
        FieldConsumer::Replication => "replication(复制)",
        FieldConsumer::Presentation => "presentation(表现)",
    }
}

fn stage_label(stage: RuleAccessStage) -> &'static str {
    match stage {
        RuleAccessStage::Observe => "observe",
        RuleAccessStage::Evaluate => "evaluate",
        RuleAccessStage::Commit => "commit",
    }
}

fn access_kind_label(kind: RuleAccessKind) -> &'static str {
    match kind {
        RuleAccessKind::Required => "required(要求存在)",
        RuleAccessKind::Read => "read(只读)",
        RuleAccessKind::DeferredWrite => "deferred_write(延迟写)",
        RuleAccessKind::DirectWrite => "direct_write(直接写)",
        RuleAccessKind::StructuralChange => "structural_change(结构变更)",
        RuleAccessKind::Event => "event(事件)",
    }
}

fn join_modes(modes: &[RuleAccessMode]) -> String {
    modes
        .iter()
        .map(|mode| match mode {
            RuleAccessMode::Read => "read",
            RuleAccessMode::DeferredWrite => "deferred_write",
            RuleAccessMode::DirectWrite => "direct_write",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn join_strings(items: &[String]) -> String {
    if items.is_empty() {
        "无".to_string()
    } else {
        items.join(", ")
    }
}

fn format_names(items: &[String]) -> String {
    if items.is_empty() {
        "[]".to_string()
    } else {
        format!("[{}]", items.join(", "))
    }
}

fn join_labels(items: impl Iterator<Item = &'static str>) -> String {
    let labels: Vec<_> = items.collect();
    if labels.is_empty() {
        "无".to_string()
    } else {
        labels.join(", ")
    }
}

fn join_field_refs(fields: &[FieldRef]) -> String {
    if fields.is_empty() {
        "无".to_string()
    } else {
        fields
            .iter()
            .map(|field| field.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn option_usize(value: Option<usize>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "未知".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DeclarationFile, HostAuthorization, RuleCapabilities};
    use crate::modding::{preflight_api4, ManifestInput};

    const ENGINE_MANIFEST: &str = include_str!("../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str = include_str!("../tests/fixtures/incubator/lab/views/thermal.jsonc");
    const TWO_RULE_SOURCE: &str = r#"{
      "schema": 2,
      "definitions": [
        {
          "id": "lab:thermal_rule",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal"] },
          "when": {
            "all": [
              {
                "op": "core:lt",
                "left": { "field": "lab:thermal.current_mc" },
                "right": { "field": "lab:thermal.target_mc" }
              }
            ]
          },
          "trigger": { "kind": "interval", "ticks": 2 },
          "actions": [
            {
              "op": "core:step_toward_i32",
              "write": "lab:thermal.current_mc",
              "target": { "field": "lab:thermal.target_mc" },
              "step": 1
            }
          ]
        },
        {
          "id": "lab:heater_rule",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:heater"] },
          "when": {
            "all": [
              {
                "op": "core:eq",
                "left": { "field": "lab:heater.enabled" },
                "right": true
              }
            ]
          },
          "trigger": { "kind": "interval", "ticks": 3 },
          "actions": [
            {
              "op": "core:step_toward_i32",
              "write": "lab:heater.step_mc",
              "target": { "field": "lab:heater.step_mc" },
              "step": 1
            }
          ]
        }
      ],
      "overrides": []
    }"#;

    fn load_incubator() -> CompiledSimulation {
        let preflight = preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .expect("incubator 清单预检必须成功");
        preflight
            .compile_simulation(
                &[
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                ],
                &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
                &[DeclarationFile::new(
                    "lab",
                    "views/thermal.jsonc",
                    LAB_VIEWS,
                )],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("incubator 必须通过唯一装配入口")
    }

    fn load_incubator_with_rules(rules_source: &str) -> CompiledSimulation {
        let preflight = preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .expect("incubator 清单预检必须成功");
        preflight
            .compile_simulation(
                &[
                    DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                    DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                    DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                ],
                &[DeclarationFile::new(
                    "lab",
                    "rules/heat.jsonc",
                    rules_source,
                )],
                &[DeclarationFile::new(
                    "lab",
                    "views/thermal.jsonc",
                    LAB_VIEWS,
                )],
                &HostAuthorization::with_stable_entity_id(),
                &RuleCapabilities::with_core_ops(),
            )
            .expect("自定义规则必须编译成功")
    }

    #[test]
    fn reference_report_is_deterministic_and_keeps_identity_and_layout() {
        let simulation = load_incubator();
        let identity_before = simulation.simulation_identity_bytes();
        let definition_before = simulation.definition().clone();
        let rules_before = simulation.rules().clone();
        let input = LayoutRuntimeInput::default();
        let first = build_layout_report(&simulation, &input).unwrap();
        let second = build_layout_report(&simulation, &input).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.render(), second.render());
        assert_eq!(first.execution_mode, ExecutionMode::Reference);
        assert!(!first.runtime_layout_changed);
        assert_eq!(simulation.simulation_identity_bytes(), identity_before);
        assert_eq!(*simulation.definition(), definition_before);
        assert_eq!(*simulation.rules(), rules_before);
        assert_eq!(first.hot_threshold, DEFAULT_HOT_THRESHOLD);
        assert!(first.hot_threshold_is_default);
        assert_eq!(
            first.definition_summary,
            DefinitionSummary {
                components: 3,
                dynamic_components: 2,
                native_components: 1,
                prototypes: 1,
                rules: 1,
                views: 1,
            }
        );
        let thermal = first
            .components
            .iter()
            .find(|component| component.id == "lab:thermal")
            .unwrap();
        assert_eq!(thermal.storage, ComponentStorageKind::Dynamic);
        assert_eq!(thermal.reference_bytes, 8);
        let heater = first
            .components
            .iter()
            .find(|component| component.id == "lab:heater")
            .unwrap();
        assert_eq!(heater.reference_bytes, 5);
        assert!(first
            .fields
            .iter()
            .all(|field| field.hotness == Hotness::Unknown));
        assert_eq!(first.baseline_read_write_conflicts.len(), 0);
        assert_eq!(first.candidates.len(), 5);
        assert!(first
            .candidates
            .iter()
            .all(|candidate| candidate.decision == CandidateDecision::Rejected));
        assert!(first
            .candidates
            .iter()
            .filter(|candidate| candidate.kind != LayoutCandidateKind::ComponentMerge)
            .all(|candidate| candidate
                .rejection_reasons
                .iter()
                .any(|reason| reason.contains("未知"))));
        assert!(first
            .unknown_runtime_data
            .iter()
            .any(|item| item.contains("ticks_observed")));
        assert!(first
            .unknown_runtime_data
            .iter()
            .any(|item| item.contains("运行增删")));
        assert!(first
            .unknown_runtime_data
            .iter()
            .any(|item| item.contains("同现/独立增删")));
        let rendered = first.render();
        assert!(rendered.contains("执行模式: reference"));
        assert!(rendered.contains("同现 / 独立增删"));
        assert!(rendered.contains("热字段"));
        assert!(rendered.contains("拒绝原因"));
        assert!(rendered.contains("未知/未提供运行数据"));
        assert!(rendered.contains("新增读写冲突"));
    }

    #[test]
    fn explicit_runtime_input_marks_hot_cold_and_pair_observations() {
        let simulation = load_incubator();
        let input = LayoutRuntimeInput {
            ticks_observed: Some(120),
            hot_threshold: Some(10),
            field_accesses: vec![
                FieldAccessObservation {
                    component: "lab:thermal".to_string(),
                    field: "current_mc".to_string(),
                    reads: 1,
                    writes: 0,
                },
                FieldAccessObservation {
                    component: "lab:thermal".to_string(),
                    field: "target_mc".to_string(),
                    reads: 100,
                    writes: 0,
                },
                FieldAccessObservation {
                    component: "lab:heater".to_string(),
                    field: "enabled".to_string(),
                    reads: 0,
                    writes: 100,
                },
                FieldAccessObservation {
                    component: "lab:heater".to_string(),
                    field: "step_mc".to_string(),
                    reads: 1,
                    writes: 0,
                },
            ],
            component_mutations: vec![
                ComponentMutationObservation {
                    component: "lab:thermal".to_string(),
                    adds: 4,
                    removes: 1,
                },
                ComponentMutationObservation {
                    component: "lab:heater".to_string(),
                    adds: 4,
                    removes: 1,
                },
            ],
            component_pairs: vec![ComponentPairObservation {
                a: "lab:heater".to_string(),
                b: "lab:thermal".to_string(),
                co_present: 50,
                only_a: 0,
                only_b: 0,
                independent_add_a: 0,
                independent_add_b: 0,
                independent_remove_a: 0,
                independent_remove_b: 0,
            }],
        };
        let report = build_layout_report(&simulation, &input).unwrap();
        assert_eq!(report.ticks_observed, Some(120));
        assert!(!report.hot_threshold_is_default);
        assert!(report
            .unknown_runtime_data
            .iter()
            .all(|item| !item.contains("字段运行访问热度")));
        assert!(report
            .unknown_runtime_data
            .iter()
            .all(|item| !item.contains("组件对运行同现/独立增删")));
        let current = report
            .fields
            .iter()
            .find(|field| field.component == "lab:thermal" && field.field == "current_mc")
            .unwrap();
        assert_eq!(current.hotness, Hotness::Cold);
        let target = report
            .fields
            .iter()
            .find(|field| field.component == "lab:thermal" && field.field == "target_mc")
            .unwrap();
        assert_eq!(target.hotness, Hotness::Hot);
        let pair = report
            .co_presence
            .iter()
            .find(|pair| pair.a == "lab:thermal" && pair.b == "lab:heater")
            .unwrap();
        let runtime = pair.runtime.as_ref().unwrap();
        assert_eq!(runtime.co_present, 50);
        assert_eq!(runtime.independent_add_a, 0);

        let thermal_reorder = report
            .candidates
            .iter()
            .find(|candidate| candidate.id == "field_reorder:lab:thermal")
            .unwrap();
        assert_eq!(
            thermal_reorder.decision,
            CandidateDecision::EligibleNotApplied
        );
        assert!(thermal_reorder.rejection_reasons.is_empty());
        assert!(thermal_reorder
            .deferral_reasons
            .iter()
            .any(|reason| reason.contains("reference")));
        let heater_reorder = report
            .candidates
            .iter()
            .find(|candidate| candidate.id == "field_reorder:lab:heater")
            .unwrap();
        assert_eq!(heater_reorder.decision, CandidateDecision::Rejected);
        assert!(heater_reorder
            .rejection_reasons
            .iter()
            .any(|reason| reason.contains("无需重排")));
        let thermal_split = report
            .candidates
            .iter()
            .find(|candidate| candidate.id == "hot_cold_split:lab:thermal")
            .unwrap();
        assert_eq!(thermal_split.decision, CandidateDecision::Rejected);
        assert_eq!(thermal_split.savings.hot_bytes_before, Some(8));
        assert_eq!(thermal_split.savings.hot_bytes_after, Some(4));
        assert_eq!(
            thermal_split.savings.avoided_cold_bytes_per_hot_access,
            Some(4)
        );
        assert!(thermal_split
            .rejection_reasons
            .iter()
            .any(|reason| reason.contains("原子性")));
        let merge = report
            .candidates
            .iter()
            .find(|candidate| candidate.kind == LayoutCandidateKind::ComponentMerge)
            .unwrap();
        assert_eq!(merge.decision, CandidateDecision::Rejected);
        assert!(merge
            .notes
            .iter()
            .any(|note| note.contains("co_present=50")));
        assert!(merge
            .rejection_reasons
            .iter()
            .any(|reason| reason.contains("同生共灭")));
        let rendered = report.render();
        assert!(rendered.contains("hotness=hot(热)"));
        assert!(rendered.contains("hotness=cold(冷)"));
        assert!(rendered.contains("co_present=50"));
    }

    #[test]
    fn runtime_input_validation_and_pair_swap_are_deterministic() {
        let simulation = load_incubator();
        let invalid_threshold = LayoutRuntimeInput {
            hot_threshold: Some(0),
            ..LayoutRuntimeInput::default()
        };
        assert_eq!(
            build_layout_report(&simulation, &invalid_threshold).unwrap_err(),
            LayoutReportError::InvalidHotThreshold
        );
        let unknown_field = LayoutRuntimeInput {
            field_accesses: vec![FieldAccessObservation {
                component: "lab:thermal".to_string(),
                field: "missing".to_string(),
                reads: 1,
                writes: 0,
            }],
            ..LayoutRuntimeInput::default()
        };
        assert_eq!(
            build_layout_report(&simulation, &unknown_field).unwrap_err(),
            LayoutReportError::UnknownField {
                component: "lab:thermal".to_string(),
                field: "missing".to_string(),
            }
        );
        let native_component = LayoutRuntimeInput {
            component_mutations: vec![ComponentMutationObservation {
                component: "engine:identity".to_string(),
                adds: 1,
                removes: 0,
            }],
            ..LayoutRuntimeInput::default()
        };
        assert_eq!(
            build_layout_report(&simulation, &native_component).unwrap_err(),
            LayoutReportError::NonDynamicComponent("engine:identity".to_string())
        );
        let duplicate_field = LayoutRuntimeInput {
            field_accesses: vec![
                FieldAccessObservation {
                    component: "lab:thermal".to_string(),
                    field: "current_mc".to_string(),
                    reads: 1,
                    writes: 0,
                },
                FieldAccessObservation {
                    component: "lab:thermal".to_string(),
                    field: "current_mc".to_string(),
                    reads: 2,
                    writes: 0,
                },
            ],
            ..LayoutRuntimeInput::default()
        };
        assert_eq!(
            build_layout_report(&simulation, &duplicate_field).unwrap_err(),
            LayoutReportError::DuplicateFieldObservation {
                component: "lab:thermal".to_string(),
                field: "current_mc".to_string(),
            }
        );
        let same_pair = LayoutRuntimeInput {
            component_pairs: vec![ComponentPairObservation {
                a: "lab:thermal".to_string(),
                b: "lab:thermal".to_string(),
                ..ComponentPairObservation::default()
            }],
            ..LayoutRuntimeInput::default()
        };
        assert!(matches!(
            build_layout_report(&simulation, &same_pair).unwrap_err(),
            LayoutReportError::InvalidPair { .. }
        ));

        let swapped = LayoutRuntimeInput {
            component_pairs: vec![ComponentPairObservation {
                a: "lab:heater".to_string(),
                b: "lab:thermal".to_string(),
                co_present: 1,
                only_a: 2,
                only_b: 3,
                independent_add_a: 4,
                independent_add_b: 5,
                independent_remove_a: 6,
                independent_remove_b: 7,
            }],
            ..LayoutRuntimeInput::default()
        };
        let report = build_layout_report(&simulation, &swapped).unwrap();
        // 规范顺序按 type_id：lab:thermal(7001) <-> lab:heater(7002)。
        let pair = report
            .co_presence
            .iter()
            .find(|pair| pair.a == "lab:thermal" && pair.b == "lab:heater")
            .unwrap();
        let runtime = pair.runtime.as_ref().unwrap();
        assert_eq!(runtime.only_a, 3);
        assert_eq!(runtime.only_b, 2);
        assert_eq!(runtime.independent_add_a, 5);
        assert_eq!(runtime.independent_add_b, 4);
        assert_eq!(runtime.independent_remove_a, 7);
        assert_eq!(runtime.independent_remove_b, 6);
    }

    #[test]
    fn merge_reports_added_read_write_conflicts_for_disjoint_rules() {
        let custom_rules = r#"{
          "schema": 2,
          "definitions": [
            {
              "id": "lab:thermal_rule",
              "phase": "engine:simulate",
              "priority": 0,
              "query": { "all": ["lab:thermal"] },
              "when": {
                "all": [
                  {
                    "op": "core:lt",
                    "left": { "field": "lab:thermal.current_mc" },
                    "right": { "field": "lab:thermal.target_mc" }
                  }
                ]
              },
              "trigger": { "kind": "interval", "ticks": 2 },
              "actions": [
                {
                  "op": "core:step_toward_i32",
                  "write": "lab:thermal.current_mc",
                  "target": { "field": "lab:thermal.target_mc" },
                  "step": 1
                }
              ]
            },
            {
              "id": "lab:heater_rule",
              "phase": "engine:simulate",
              "priority": 0,
              "query": { "all": ["lab:heater"] },
              "when": {
                "all": [
                  {
                    "op": "core:eq",
                    "left": { "field": "lab:heater.enabled" },
                    "right": true
                  }
                ]
              },
              "trigger": { "kind": "interval", "ticks": 3 },
              "actions": [
                {
                  "op": "core:step_toward_i32",
                  "write": "lab:heater.step_mc",
                  "target": { "field": "lab:heater.step_mc" },
                  "step": 1
                }
              ]
            }
          ],
          "overrides": []
        }"#;
        let simulation = load_incubator_with_rules(custom_rules);
        let report = build_layout_report(&simulation, &LayoutRuntimeInput::default()).unwrap();
        assert!(report.baseline_read_write_conflicts.is_empty());
        let merge = report
            .candidates
            .iter()
            .find(|candidate| candidate.kind == LayoutCandidateKind::ComponentMerge)
            .unwrap();
        assert_eq!(merge.decision, CandidateDecision::Rejected);
        assert_eq!(merge.added_conflicts.len(), 1);
        let conflict = &merge.added_conflicts[0];
        assert_eq!(conflict.physical_component, "lab:thermal+lab:heater");
        assert!(conflict.modes_a.iter().any(|mode| matches!(
            mode,
            RuleAccessMode::DeferredWrite | RuleAccessMode::DirectWrite
        )));
        assert!(merge
            .rejection_reasons
            .iter()
            .any(|reason| reason.contains("读写冲突")));
        assert!(merge
            .rejection_reasons
            .iter()
            .any(|reason| reason.contains("查询需区分缺席")));
        assert!(report
            .render()
            .contains("component_merge:lab:thermal+lab:heater"));
    }

    fn expect_limit(
        simulation: &CompiledSimulation,
        input: &LayoutRuntimeInput,
        limits: &LayoutReportLimits,
        metric: &'static str,
        estimated: u64,
        limit: u64,
    ) {
        assert_eq!(
            build_layout_report_with_limits(simulation, input, limits).unwrap_err(),
            LayoutReportError::WorkLimitExceeded {
                metric,
                estimated,
                limit,
            }
        );
    }

    #[test]
    fn checked_work_estimate_records_hard_limits_and_rejects_before_work() {
        let simulation = load_incubator();
        let input = LayoutRuntimeInput::default();
        let limits = LayoutReportLimits::default();
        let estimate = estimate_layout_work_checked(&simulation, &input, &limits).unwrap();
        assert_eq!(
            estimate,
            LayoutWorkEstimate {
                input_items: 0,
                dynamic_components: 2,
                dynamic_fields: 4,
                prototypes: 1,
                rules: 1,
                dynamic_pairs: 1,
                pair_prototype_checks: 1,
                pair_rule_checks: 1,
                rule_accesses_upper_bound: 10,
                field_rule_access_checks: 40,
                pair_rule_access_checks: 10,
                rule_pairs: 0,
                rule_pair_checks: 0,
                candidates_upper_bound: 5,
                candidate_rule_access_checks: 50,
            }
        );
        let report = build_layout_report(&simulation, &input).unwrap();
        assert_eq!(report.limits, limits);
        assert_eq!(report.work_estimate, estimate);
        let rendered = report.render();
        assert!(rendered.contains("资源硬上限与 checked 预估工作量"));
        assert!(rendered.contains("硬上限:"));
        assert!(rendered.contains(&format!(
            "pair_prototype_checks<={}",
            limits.max_pair_prototype_checks
        )));
        assert!(rendered.contains("candidates_upper_bound=5"));

        let mut pair_limit = limits;
        pair_limit.max_dynamic_pairs = 0;
        expect_limit(&simulation, &input, &pair_limit, "dynamic_pairs", 1, 0);

        let mut prototype_limit = limits;
        prototype_limit.max_pair_prototype_checks = 0;
        expect_limit(
            &simulation,
            &input,
            &prototype_limit,
            "pair_prototype_checks",
            1,
            0,
        );

        let mut pair_rule_limit = limits;
        pair_rule_limit.max_pair_rule_checks = 0;
        expect_limit(
            &simulation,
            &input,
            &pair_rule_limit,
            "pair_rule_checks",
            1,
            0,
        );

        let mut access_limit = limits;
        access_limit.max_rule_accesses = 9;
        expect_limit(
            &simulation,
            &input,
            &access_limit,
            "rule_accesses_upper_bound",
            10,
            9,
        );

        let mut field_access_limit = limits;
        field_access_limit.max_field_rule_access_checks = 39;
        expect_limit(
            &simulation,
            &input,
            &field_access_limit,
            "field_rule_access_checks",
            40,
            39,
        );

        let mut pair_access_limit = limits;
        pair_access_limit.max_pair_rule_access_checks = 9;
        expect_limit(
            &simulation,
            &input,
            &pair_access_limit,
            "pair_rule_access_checks",
            10,
            9,
        );

        let mut candidate_limit = limits;
        candidate_limit.max_candidates = 4;
        expect_limit(
            &simulation,
            &input,
            &candidate_limit,
            "candidates_upper_bound",
            5,
            4,
        );

        let mut candidate_access_limit = limits;
        candidate_access_limit.max_candidate_rule_access_checks = 49;
        expect_limit(
            &simulation,
            &input,
            &candidate_access_limit,
            "candidate_rule_access_checks",
            50,
            49,
        );

        // 恰好在边界上的上限必须放行。
        let mut exact = limits;
        exact.max_candidates = 5;
        assert!(build_layout_report_with_limits(&simulation, &input, &exact).is_ok());

        let mut one_input_limit = limits;
        one_input_limit.max_input_items = 0;
        let one_input = LayoutRuntimeInput {
            field_accesses: vec![FieldAccessObservation {
                component: "lab:thermal".to_string(),
                field: "current_mc".to_string(),
                reads: 1,
                writes: 0,
            }],
            ..LayoutRuntimeInput::default()
        };
        expect_limit(
            &simulation,
            &one_input,
            &one_input_limit,
            "input_items",
            1,
            0,
        );
        let mut exact_input_limit = limits;
        exact_input_limit.max_input_items = 1;
        assert!(
            build_layout_report_with_limits(&simulation, &one_input, &exact_input_limit).is_ok()
        );

        // 规则对 × 合并候选检查上限：两条规则时 rule_pairs=1，rule_pair_checks=2。
        let two_rules = load_incubator_with_rules(TWO_RULE_SOURCE);
        let mut rule_pair_limit = limits;
        rule_pair_limit.max_rule_pair_checks = 1;
        expect_limit(
            &two_rules,
            &input,
            &rule_pair_limit,
            "rule_pair_checks",
            2,
            1,
        );
        let mut exact_rule_pair_limit = limits;
        exact_rule_pair_limit.max_rule_pair_checks = 2;
        assert!(
            build_layout_report_with_limits(&two_rules, &input, &exact_rule_pair_limit).is_ok()
        );

        // 超限诊断必须早于输入校验/枚举：无效输入也不能先被克隆或校验。
        let invalid_input = LayoutRuntimeInput {
            field_accesses: vec![FieldAccessObservation {
                component: "missing:component".to_string(),
                field: "x".to_string(),
                reads: 1,
                writes: 0,
            }],
            ..LayoutRuntimeInput::default()
        };
        expect_limit(
            &simulation,
            &invalid_input,
            &candidate_limit,
            "candidates_upper_bound",
            5,
            4,
        );

        // checked 溢出边界。
        assert_eq!(
            checked_add_metric(u64::MAX, 1, "test_add"),
            Err(LayoutReportError::WorkEstimateOverflow { metric: "test_add" })
        );
        assert_eq!(
            checked_mul_metric(u64::MAX, 2, "test_mul"),
            Err(LayoutReportError::WorkEstimateOverflow { metric: "test_mul" })
        );
        assert_eq!(
            checked_pairs(u64::MAX, "test_pairs"),
            Err(LayoutReportError::WorkEstimateOverflow {
                metric: "test_pairs"
            })
        );
        assert_eq!(checked_pairs(0, "test_pairs"), Ok(0));
        assert_eq!(checked_pairs(1, "test_pairs"), Ok(0));
        assert_eq!(checked_pairs(3, "test_pairs"), Ok(3));
    }

    #[test]
    fn bounded_layout_input_read_accepts_limit_and_rejects_above_line() {
        let mut at_limit = b"{}".to_vec();
        at_limit.resize(MAX_LAYOUT_INPUT_BYTES as usize, b' ');
        let parsed = read_layout_input_bounded(std::io::Cursor::new(at_limit)).unwrap();
        assert_eq!(parsed, LayoutRuntimeInput::default());

        let mut over = b"{}".to_vec();
        over.resize((MAX_LAYOUT_INPUT_BYTES + 1) as usize, b' ');
        let error = read_layout_input_bounded(std::io::Cursor::new(over)).unwrap_err();
        assert!(error.contains("超过有界读取上限"), "{error}");
        assert!(
            error.contains(&MAX_LAYOUT_INPUT_BYTES.to_string()),
            "{error}"
        );

        let mut huge = std::io::repeat(b' ');
        let error = read_layout_input_bounded(&mut huge).unwrap_err();
        assert!(error.contains("超过有界读取上限"), "{error}");
    }
}

//! 规则运行时主线：Observe → Evaluate → Commit 接入固定步调度。
//!
//! 仅通过 `DynamicWorld` 读写冻结动态组件；求值阶段按规则安装只读 Bevy
//! 系统，各自通过 `OnceLock` 发布不可变观察快照上的求值结果。

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use bevy::ecs::component::ComponentId;
use bevy::prelude::*;
use bevy::time::Fixed;

use super::eval::precompiled::{EvalPolicy, Kernel, PrecompiledRule};
use super::eval::{ActionResult, EvalError, FieldKey, HostRequestIntent, WriteIntent};
use crate::definition::rules::HostRequestArgument;
use crate::definition::{
    CompiledSimulation, FieldId, FieldValue, RulePhase, RulePlan, StableTypeId,
};
use crate::dynamic::{DynamicError, DynamicValue, DynamicWorld, RuleReadBatch, RuleReadParam};
use crate::identity::StableEntityId;
use crate::rules::Active;
use crate::sim::{EngineSet, EngineSetPlugin, DEFAULT_FIXED_HZ};

mod checkpoint;
mod direct;
pub mod execution_plan;
pub mod fusion;
pub mod trace;
pub use checkpoint::{
    capture, restore, restore_candidate, restore_candidate_ordered,
    restore_candidate_ordered_with_host, restore_candidate_with_host, CheckpointError,
};
pub use execution_plan::{
    build_candidate_execution_plan_report, build_default_execution_plan_report,
    build_execution_plan_report, collect_rule_access_set, render_execution_plan_report,
    CommitSystemPlan, DependencyKind, EvaluationKind, EvaluationPath, EvaluationSystemPlan,
    ExecutionPlanPolicy, ExecutionPlanReport, ExecutionPlanVariant, LayoutAnalysisRelation,
    ObservationSystemPlan, PhaseExecutionPlan, RuleAccessSet, RuleDependency, RuleExecutionPlan,
    RuleHostRequestPlan, SerialBarrier, SerialBarrierKind, EXECUTION_PLAN_SCHEMA_VERSION,
};
pub use fusion::{install_with_fusion_policy, FusionPolicy};
pub use trace::{
    RuleTrace, RuleTraceAction, RuleTraceCommand, RuleTraceConflict, RuleTraceRecord,
    SimulationTrace, TraceAction, TraceCommand, TraceConflict, TraceRecord, DEFAULT_TRACE_CAPACITY,
    MAX_TRACE_RECORDS,
};

/// 默认单步观察主体上限。
pub const DEFAULT_MAX_SUBJECTS: usize = 262_144;
/// 默认单步规则-主体求值上限。
pub const DEFAULT_MAX_EVALUATIONS: usize = 1_048_576;
/// 默认单步写入命令上限。
pub const DEFAULT_MAX_COMMANDS: usize = 65_536;

/// 运行时预算；在分配或迭代前约束主体、求值和命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub max_subjects: usize,
    pub max_evaluations: usize,
    pub max_commands: usize,
}

impl Budget {
    /// 显式构造单步预算。
    #[must_use]
    pub const fn new(max_subjects: usize, max_evaluations: usize, max_commands: usize) -> Self {
        Self {
            max_subjects,
            max_evaluations,
            max_commands,
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_subjects: DEFAULT_MAX_SUBJECTS,
            max_evaluations: DEFAULT_MAX_EVALUATIONS,
            max_commands: DEFAULT_MAX_COMMANDS,
        }
    }
}

/// 运行时阶段，用于结构化故障定位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeStage {
    Observe,
    Evaluate,
    Commit,
}

impl fmt::Display for RuntimeStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Observe => "observe",
            Self::Evaluate => "evaluate",
            Self::Commit => "commit",
        })
    }
}

/// 运行时故障；故障后冻结后续固定步直至恢复流程处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeFault {
    TickOverflow,
    BudgetExceeded {
        stage: RuntimeStage,
        resource: &'static str,
        limit: usize,
        actual: usize,
    },
    IdentityZero,
    IdentityDuplicate {
        stable_id: u64,
    },
    Dynamic {
        stage: RuntimeStage,
        rule: Option<String>,
        stable_id: Option<u64>,
        error: DynamicError,
    },
    UnsupportedValue {
        rule: String,
        stable_id: u64,
        field: FieldKey,
    },
    Evaluation {
        rule: String,
        stable_id: u64,
        error: EvalError,
    },
    DuplicateWrite {
        stable_id: u64,
        component_id: StableTypeId,
        field_id: FieldId,
    },
    StaleSubject {
        stable_id: u64,
    },
    StaleObservation {
        expected_tick: Option<u64>,
        actual_tick: u64,
    },
    StalePublication {
        rule: String,
        expected_tick: u64,
        actual_tick: u64,
    },
    MissingObservation,
    MissingPublication {
        rule: String,
    },
    DuplicatePublication {
        rule: String,
    },
    /// 宿主系统报告的外部故障（例如动态生存存储或出生初始化失败）。
    Host(String),
    Internal(&'static str),
}

impl fmt::Display for RuntimeFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TickOverflow => write!(f, "simulation tick overflow"),
            Self::BudgetExceeded {
                stage,
                resource,
                limit,
                actual,
            } => write!(f, "{stage}: {resource} budget exceeded: {actual} > {limit}"),
            Self::IdentityZero => write!(f, "stable entity identity cannot be 0"),
            Self::IdentityDuplicate { stable_id } => {
                write!(f, "duplicate stable entity identity {stable_id}")
            }
            Self::Dynamic {
                stage,
                rule,
                stable_id,
                error,
            } => write!(
                f,
                "{stage}: dynamic error (rule={rule:?}, subject={stable_id:?}): {error}"
            ),
            Self::UnsupportedValue {
                rule,
                stable_id,
                field,
            } => write!(
                f,
                "rule {rule} subject {stable_id}: unsupported value at {}.{}",
                field.component_id.get(),
                field.field_id.get()
            ),
            Self::Evaluation {
                rule,
                stable_id,
                error,
            } => write!(
                f,
                "rule {rule} subject {stable_id}: evaluation failed: {error:?}"
            ),
            Self::DuplicateWrite {
                stable_id,
                component_id,
                field_id,
            } => write!(
                f,
                "subject {stable_id}: duplicate absolute write to {}.{}",
                component_id.get(),
                field_id.get()
            ),
            Self::StaleSubject { stable_id } => {
                write!(f, "subject {stable_id} is stale at commit")
            }
            Self::StaleObservation {
                expected_tick,
                actual_tick,
            } => write!(
                f,
                "observation tick {actual_tick} does not match expected {expected_tick:?}"
            ),
            Self::StalePublication {
                rule,
                expected_tick,
                actual_tick,
            } => write!(
                f,
                "rule {rule}: publication tick {actual_tick} != {expected_tick}"
            ),
            Self::MissingObservation => write!(f, "missing observation snapshot"),
            Self::MissingPublication { rule } => {
                write!(f, "missing evaluation publication for {rule}")
            }
            Self::DuplicatePublication { rule } => {
                write!(f, "duplicate evaluation publication for {rule}")
            }
            Self::Host(message) => write!(f, "host error: {message}"),
            Self::Internal(message) => write!(f, "internal runtime error: {message}"),
        }
    }
}

impl std::error::Error for RuntimeFault {}

/// 运行时安装失败。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallError {
    Backend { rule: String, reason: String },
    AlreadyInstalled,
    Bind(DynamicError),
    Query(DynamicError),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend { rule, reason } => write!(f, "cannot compile rule {rule}: {reason}"),
            Self::AlreadyInstalled => write!(f, "simulation runtime already installed"),
            Self::Bind(error) => write!(f, "failed to bind dynamic world: {error}"),
            Self::Query(error) => write!(f, "failed to build rule read query: {error}"),
        }
    }
}

impl std::error::Error for InstallError {}

/// 公开只读运行状态（同时是运行时资源）。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct SimulationState {
    tick: u64,
    active: BTreeMap<String, Timers>,
    fault: Option<RuntimeFault>,
    paused: bool,
    in_step: bool,
    step_authorized: bool,
    step_tick: Option<u64>,
    simulate_done: bool,
    step_evaluations: usize,
    step_commands: usize,
}

/// 同期触发时仅存一次到期值。对外按稳定 ID 展开，表示方式不进入状态比较及快照。
#[derive(Clone, Debug, Eq)]
enum Timers {
    Uniform { ids: Vec<u64>, next: Active },
    Individual(Vec<(u64, Active)>),
}

impl PartialEq for Timers {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Timers {
    fn iter(&self) -> impl Iterator<Item = (u64, Active)> + '_ {
        let (individual, uniform, next): (&[_], &[_], _) = match self {
            Self::Individual(items) => (items, &[], Active::Entered),
            Self::Uniform { ids, next } => (&[], ids, *next),
        };
        individual
            .iter()
            .copied()
            .chain(uniform.iter().map(move |&id| (id, next)))
    }

    fn remove(&mut self, stable: u64) {
        match self {
            Self::Individual(items) => {
                if let Ok(index) = items.binary_search_by_key(&stable, |item| item.0) {
                    items.remove(index);
                }
            }
            Self::Uniform { ids, .. } => {
                if let Ok(index) = ids.binary_search(&stable) {
                    ids.remove(index);
                }
            }
        }
    }
}

impl SimulationState {
    /// 上次完整提交的权威固定步。
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// 指定稳定主体某 interval 规则的下次到期步；不存在表示未进入、已进入或已取消。
    #[must_use]
    pub fn due(&self, stable_id: u64, rule_id: &str) -> Option<u64> {
        match self.active_for(stable_id, rule_id) {
            Some(Active::Due(due)) => Some(due),
            Some(Active::Entered) | None => None,
        }
    }

    /// 指定稳定主体某 on_enter 规则当前是否处于已进入状态。
    #[must_use]
    pub fn entered(&self, stable_id: u64, rule_id: &str) -> bool {
        matches!(self.active_for(stable_id, rule_id), Some(Active::Entered))
    }

    /// 按稳定主体与规则升序遍历全部活动到期步。
    pub fn dues(&self) -> impl Iterator<Item = (u64, &str, u64)> + '_ {
        let mut dues: Vec<(u64, &str, u64)> = self
            .active
            .iter()
            .flat_map(|(rule_id, entries)| {
                entries
                    .iter()
                    .filter_map(move |(stable_id, active)| match active {
                        Active::Due(due) => Some((stable_id, rule_id.as_str(), due)),
                        Active::Entered => None,
                    })
            })
            .collect();
        dues.sort_by(|left, right| (left.0, left.1).cmp(&(right.0, right.1)));
        dues.into_iter()
    }

    fn timers(&self, rule_id: &str) -> impl Iterator<Item = (u64, Active)> + '_ {
        self.active.get(rule_id).into_iter().flat_map(Timers::iter)
    }

    #[cfg(test)]
    fn active_slice(&self, rule_id: &str) -> Vec<(u64, Active)> {
        self.timers(rule_id).collect()
    }

    fn active_for(&self, stable_id: u64, rule_id: &str) -> Option<Active> {
        match self.active.get(rule_id)? {
            Timers::Uniform { ids, next } => ids.binary_search(&stable_id).ok().map(|_| *next),
            Timers::Individual(entries) => entries
                .binary_search_by_key(&stable_id, |&(id, _)| id)
                .ok()
                .map(|index| entries[index].1),
        }
    }

    /// 首个故障；`None` 表示健康。
    #[must_use]
    pub fn fault(&self) -> Option<&RuntimeFault> {
        self.fault.as_ref()
    }

    /// 是否处于暂停状态。
    #[must_use]
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// 是否处于暂停状态。
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// 当前权威固定步是否已开始且尚未在 `ReactionCommit` 结束。
    ///
    /// 宿主门控用它在步中暂停时放行本步余下阶段；故障仍由 `fault` 单独阻断。
    #[must_use]
    pub fn in_step(&self) -> bool {
        self.in_step
    }

    /// 宿主门控是否已批准当前固定步在步中暂停后继续完成。
    #[must_use]
    pub fn step_authorized(&self) -> bool {
        self.step_authorized
    }

    /// 由外部固定步门控记录当前步授权；仅影响暂停边界，不改变故障语义。
    pub fn set_step_authorized(&mut self, authorized: bool) {
        self.step_authorized = authorized;
    }

    /// 暂停后续固定步推进。
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// 恢复固定步推进；已故障的运行时拒绝恢复并保留首个故障。
    pub fn resume(&mut self) -> bool {
        if self.fault.is_some() {
            return false;
        }
        self.paused = false;
        true
    }

    /// 由宿主系统报告故障；沿用运行时首错保留规则，后续故障不会覆盖首错。
    pub fn fail_host(&mut self, message: impl Into<String>) {
        self.set_fault(RuntimeFault::Host(message.into()));
    }

    /// 显式设置暂停状态。
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// 主体真正离开 World 后清理其全部规则激活状态。
    pub fn forget_subject(&mut self, stable_id: u64) {
        for entries in self.active.values_mut() {
            entries.remove(stable_id);
        }
    }

    fn phase_ready(&self, phase: RulePhase) -> bool {
        if self.fault.is_some() || !self.in_step {
            return false;
        }
        match phase {
            RulePhase::EngineSimulate => self.step_tick.is_some() && !self.simulate_done,
            RulePhase::EngineReaction => self.simulate_done,
        }
    }

    fn set_fault(&mut self, fault: RuntimeFault) {
        if self.fault.is_none() {
            self.fault = Some(fault);
        }
    }

    fn set_active(&mut self, stable_id: u64, rule_id: &str, active: Option<Active>) {
        match active {
            Some(active) => {
                let entries = match self.active.get_mut(rule_id) {
                    Some(entries) => entries,
                    None => {
                        self.active
                            .insert(rule_id.to_string(), Timers::Individual(Vec::new()));
                        self.active
                            .get_mut(rule_id)
                            .expect("inserted rule active buffer")
                    }
                };
                if matches!(entries, Timers::Uniform { .. }) {
                    *entries = Timers::Individual(entries.iter().collect());
                }
                let Timers::Individual(entries) = entries else {
                    unreachable!()
                };
                match entries.binary_search_by_key(&stable_id, |&(id, _)| id) {
                    Ok(index) => entries[index].1 = active,
                    Err(index) => entries.insert(index, (stable_id, active)),
                }
            }
            None => {
                if let Some(entries) = self.active.get_mut(rule_id) {
                    entries.remove(stable_id);
                }
            }
        }
    }

    fn replace_active(&mut self, rule_id: &str, subjects: &[SubjectOutcome]) {
        if let Some(Timers::Individual(entries)) = self.active.get_mut(rule_id) {
            entries.clear();
            entries.extend(subjects.iter().filter_map(|subject| {
                subject
                    .next_active
                    .map(|active| (subject.stable_id, active))
            }));
            return;
        }
        let entries: Vec<(u64, Active)> = subjects
            .iter()
            .filter_map(|subject| {
                subject
                    .next_active
                    .map(|active| (subject.stable_id, active))
            })
            .collect();
        if !entries.is_empty() || self.active.contains_key(rule_id) {
            self.active
                .insert(rule_id.to_string(), Timers::Individual(entries));
        }
    }
}

/// 暂停已安装运行时的后续固定步；返回是否存在运行时状态。
pub fn pause(world: &mut World) -> bool {
    let Some(mut state) = world.get_resource_mut::<SimulationState>() else {
        return false;
    };
    state.pause();
    true
}

/// 恢复已安装运行时；已故障时拒绝恢复并返回 `false`。
pub fn resume(world: &mut World) -> bool {
    let Some(mut state) = world.get_resource_mut::<SimulationState>() else {
        return false;
    };
    state.resume()
}

/// 读取运行时状态；未安装返回 `None`。
#[must_use]
pub fn state(world: &World) -> Option<&SimulationState> {
    world.get_resource::<SimulationState>()
}

/// 阶段提交后的只读宿主请求记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequestRecord {
    pub stable_id: u64,
    pub rule_id: String,
    pub phase: RulePhase,
    pub action_index: usize,
    pub op: String,
    pub version: u32,
    pub argument: HostRequestArgument,
    pub tick: u64,
}

/// 宿主在阶段提交后消费的只读请求输出；每 tick 开始时清空。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct HostRequestOutput {
    simulate: Vec<HostRequestRecord>,
    reaction: Vec<HostRequestRecord>,
}

impl HostRequestOutput {
    /// `engine:simulate` 阶段提交后的有序请求。
    #[must_use]
    pub fn simulate(&self) -> &[HostRequestRecord] {
        &self.simulate
    }

    /// `engine:reaction` 阶段提交后的有序请求。
    #[must_use]
    pub fn reaction(&self) -> &[HostRequestRecord] {
        &self.reaction
    }

    fn clear(&mut self) {
        self.simulate.clear();
        self.reaction.clear();
    }

    fn set(&mut self, phase: RulePhase, requests: Vec<HostRequestRecord>) {
        match phase {
            RulePhase::EngineSimulate => self.simulate = requests,
            RulePhase::EngineReaction => self.reaction = requests,
        }
    }
}

/// 读取当前 tick 的阶段提交请求输出；未安装返回 `None`。
#[must_use]
pub fn requests(world: &World) -> Option<&HostRequestOutput> {
    world.get_resource::<HostRequestOutput>()
}

struct RuleRuntime {
    id: String,
    priority: i16,
    plan: RulePlan,
    phase: RulePhase,
    query: Vec<StableTypeId>,
    precompiled: Option<PrecompiledRule>,
    kernel: Option<Kernel>,
}

/// 当前 World 实际持有可执行机器码的规则数。静态执行计划不触发代码生成。
pub fn jit_rule_count(world: &World) -> usize {
    world.get_resource::<RuntimeData>().map_or(0, |data| {
        data.rules
            .iter()
            .filter(|rule| rule.kernel.as_ref().is_some_and(Kernel::is_jit))
            .count()
    })
}

#[derive(Resource)]
struct RuntimeData {
    dynamic: DynamicWorld,
    rules: Arc<Vec<RuleRuntime>>,
    simulate_rules: Arc<Vec<usize>>,
    reaction_rules: Arc<Vec<usize>>,
    budget: Budget,
    identity: Vec<u8>,
    excluded_markers: Vec<ComponentId>,
}

impl RuntimeData {
    fn phase_rules(&self, phase: RulePhase) -> Arc<Vec<usize>> {
        match phase {
            RulePhase::EngineSimulate => Arc::clone(&self.simulate_rules),
            RulePhase::EngineReaction => Arc::clone(&self.reaction_rules),
        }
    }
}

struct ObservationSnapshot {
    tick: u64,
    rules: Vec<RuleObservation>,
}

#[derive(Default)]
struct RuleObservation {
    batch: RuleReadBatch,
    direct_count: Option<usize>,
}

fn field_value(value: DynamicValue) -> Option<FieldValue> {
    match value {
        DynamicValue::I32(v) => Some(FieldValue::I32(v)),
        DynamicValue::Bool(v) => Some(FieldValue::Bool(v)),
        DynamicValue::StableEntityId(_) => None,
    }
}

struct RulePublication {
    column: Option<Arc<ColumnPublication>>,
    rule_index: usize,
    tick: u64,
    subjects: Vec<SubjectOutcome>,
    actions: ActionResult,
}

struct ColumnPublication {
    current: Option<(Entity, usize)>,
    matches: usize,
    writes: usize,
    entities: Vec<Entity>,
    ids: Vec<StableEntityId>,
    selected: Vec<u32>,
    outputs: Vec<i32>,
    ty: StableTypeId,
    field: FieldId,
    next: Active,
    old: Option<Active>,
}

#[cfg(any(test, feature = "validation"))]
#[derive(Resource, Default)]
struct ColumnCommits {
    batches: usize,
    writes: usize,
    immediate: usize,
}

#[cfg(test)]
pub(crate) fn immediate_commits(world: &World) -> usize {
    world
        .get_resource::<ColumnCommits>()
        .map_or(0, |c| c.immediate)
}

/// 验证用：成功通过密集列事务提交的批次数，不计入规范模拟状态。
#[cfg(any(test, feature = "validation"))]
pub fn column_commits(world: &World) -> usize {
    world
        .get_resource::<ColumnCommits>()
        .map_or(0, |c| c.batches)
}

/// 验证用：已成功写入的密集列行数（累计），不进入规范快照。
#[cfg(any(test, feature = "validation"))]
pub fn column_writes(world: &World) -> usize {
    world
        .get_resource::<ColumnCommits>()
        .map_or(0, |c| c.writes)
}

struct SubjectOutcome {
    stable_id: u64,
    entity: Entity,
    next_active: Option<Active>,
    writes: std::ops::Range<usize>,
    requests: std::ops::Range<usize>,
}

#[derive(Resource, Default)]
struct SharedObservation {
    simulate: Option<Arc<ObservationSnapshot>>,
    reaction: Option<Arc<ObservationSnapshot>>,
}

impl SharedObservation {
    fn get(&self, phase: RulePhase) -> Option<&Arc<ObservationSnapshot>> {
        match phase {
            RulePhase::EngineSimulate => self.simulate.as_ref(),
            RulePhase::EngineReaction => self.reaction.as_ref(),
        }
    }

    fn set(&mut self, phase: RulePhase, snapshot: Option<Arc<ObservationSnapshot>>) {
        match phase {
            RulePhase::EngineSimulate => self.simulate = snapshot,
            RulePhase::EngineReaction => self.reaction = snapshot,
        }
    }
}

struct RuleSlot {
    output: OnceLock<Result<RulePublication, RuntimeFault>>,
    duplicate: AtomicBool,
}

impl RuleSlot {
    fn new() -> Self {
        Self {
            output: OnceLock::new(),
            duplicate: AtomicBool::new(false),
        }
    }

    fn publish(&self, publication: Result<RulePublication, RuntimeFault>) {
        if self.output.set(publication).is_err() {
            self.duplicate.store(true, Ordering::Relaxed);
        }
    }

    fn take(&mut self) -> Result<RulePublication, SlotTakeError> {
        if *self.duplicate.get_mut() {
            return Err(SlotTakeError::Duplicate);
        }
        match self.output.take() {
            Some(Ok(publication)) => Ok(publication),
            Some(Err(fault)) => Err(SlotTakeError::Fault(fault)),
            None => Err(SlotTakeError::Missing),
        }
    }

    fn reset(&mut self) {
        let _ = self.output.take();
        *self.duplicate.get_mut() = false;
    }
}

struct ObserveSlot {
    output: OnceLock<Result<RuleObservation, RuntimeFault>>,
    duplicate: AtomicBool,
}

impl ObserveSlot {
    fn new() -> Self {
        Self {
            output: OnceLock::new(),
            duplicate: AtomicBool::new(false),
        }
    }

    fn publish(&self, observation: Result<RuleObservation, RuntimeFault>) {
        if self.output.set(observation).is_err() {
            self.duplicate.store(true, Ordering::Relaxed);
        }
    }

    fn take(&mut self) -> Result<RuleObservation, SlotTakeError> {
        if *self.duplicate.get_mut() {
            return Err(SlotTakeError::Duplicate);
        }
        match self.output.take() {
            Some(Ok(observation)) => Ok(observation),
            Some(Err(fault)) => Err(SlotTakeError::Fault(fault)),
            None => Err(SlotTakeError::Missing),
        }
    }

    fn reset(&mut self) {
        let _ = self.output.take();
        *self.duplicate.get_mut() = false;
    }
}

enum SlotTakeError {
    Missing,
    Duplicate,
    Fault(RuntimeFault),
}

#[derive(Resource, Default)]
struct Frame {
    slots: Vec<RuleSlot>,
}

#[derive(Resource, Default)]
struct ObserveFrame {
    slots: Vec<ObserveSlot>,
    halted: AtomicBool,
    active: AtomicBool,
    enforce_subjects: AtomicBool,
    remaining_evaluations: AtomicUsize,
    consumed_evaluations: AtomicUsize,
    identity_error: OnceLock<RuntimeFault>,
}

impl ObserveFrame {
    fn new(rule_count: usize) -> Self {
        Self {
            slots: (0..rule_count).map(|_| ObserveSlot::new()).collect(),
            halted: AtomicBool::new(false),
            active: AtomicBool::new(false),
            enforce_subjects: AtomicBool::new(false),
            remaining_evaluations: AtomicUsize::new(0),
            consumed_evaluations: AtomicUsize::new(0),
            identity_error: OnceLock::new(),
        }
    }

    fn deactivate(&mut self) {
        self.active.store(false, Ordering::Release);
    }

    fn begin_phase(&mut self, remaining_evaluations: usize, enforce_subjects: bool) {
        for slot in &mut self.slots {
            slot.reset();
        }
        self.halted.store(false, Ordering::Release);
        self.active.store(true, Ordering::Release);
        self.enforce_subjects
            .store(enforce_subjects, Ordering::Release);
        self.remaining_evaluations
            .store(remaining_evaluations, Ordering::Release);
        self.consumed_evaluations.store(0, Ordering::Release);
        let _ = self.identity_error.take();
    }

    fn enforces_subjects(&self) -> bool {
        self.enforce_subjects.load(Ordering::Acquire)
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn is_halted(&self) -> bool {
        self.halted.load(Ordering::Acquire)
    }

    fn halt_with_identity(&self, fault: RuntimeFault) {
        if self.identity_error.set(fault).is_ok() {
            self.halted.store(true, Ordering::Release);
        }
    }

    fn remaining(&self) -> usize {
        self.remaining_evaluations.load(Ordering::Acquire)
    }

    fn consume(&self, count: usize) {
        let remaining = self.remaining().saturating_sub(count);
        self.remaining_evaluations
            .store(remaining, Ordering::Release);
        self.consumed_evaluations.fetch_add(count, Ordering::AcqRel);
    }

    fn take_consumed(&self) -> usize {
        self.consumed_evaluations.swap(0, Ordering::AcqRel)
    }
}

/// 公开的两阶段 Observe → Evaluate → Commit 调度集合。
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeSet {
    /// `engine:simulate` 观察（`EngineSet::Decision` 内）
    SimulateObserve,
    /// `engine:simulate` 求值
    SimulateEvaluate,
    /// `engine:simulate` 提交；之后宿主可在 `EngineSet::Combat` 结算请求
    SimulateCommit,
    /// `engine:reaction` 观察（`EngineSet::Reaction` 内）
    ReactionObserve,
    /// `engine:reaction` 求值
    ReactionEvaluate,
    /// `engine:reaction` 提交并推进整 tick
    ReactionCommit,
}

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RuleObserveSet(usize);

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ObservePhaseSet {
    Setup(RulePhase),
    Validate(RulePhase),
    Finish(RulePhase),
}

#[derive(Resource)]
struct PreparedBackend {
    identity: Vec<u8>,
    rules: Vec<RuleRuntime>,
}

/// 在注册插件之前编译全部规则。成功后冻结本 World 的后端，下一次 install 消费结果。
/// 编译失败不会插入资源、注册组件或安装系统。
pub fn prepare_backend(app: &mut App, simulation: &CompiledSimulation) -> Result<(), InstallError> {
    if app.world().contains_resource::<RuntimeData>()
        || app.world().contains_resource::<PreparedBackend>()
    {
        return Err(InstallError::AlreadyInstalled);
    }
    let rules = compile_backend(app, simulation)?;
    app.insert_resource(PreparedBackend {
        rules,
        identity: simulation.simulation_identity_bytes(),
    });
    Ok(())
}

fn compile_backend(
    app: &App,
    simulation: &CompiledSimulation,
) -> Result<Vec<RuleRuntime>, InstallError> {
    let policy = app
        .world()
        .get_resource::<EvalPolicy>()
        .copied()
        .unwrap_or_default();
    if !cfg!(any(test, feature = "validation")) && !policy.automatic() {
        return Err(InstallError::Backend {
            rule: "<policy>".into(),
            reason: "comparison evaluators require the validation feature".into(),
        });
    }
    let mut rules = build_rule_runtimes(simulation, policy);
    if policy.automatic() {
        let provider = app.world().get_resource::<super::RuleBackendProvider>();
        for rule in &mut rules {
            let ir = rule
                .precompiled
                .as_ref()
                .ok_or_else(|| InstallError::Backend {
                    rule: rule.id.clone(),
                    reason: "unsupported rule IR".into(),
                })?;
            rule.kernel = Some(Kernel::compile(ir, &rule.plan, provider).map_err(|reason| {
                InstallError::Backend {
                    rule: rule.id.clone(),
                    reason,
                }
            })?);
        }
    }
    Ok(rules)
}

/// 安装规则运行时，绑定冻结定义并返回宿主动态世界凭据。
pub fn install(
    app: &mut App,
    simulation: CompiledSimulation,
    budget: Budget,
) -> Result<DynamicWorld, InstallError> {
    if app.world().contains_resource::<RuntimeData>() {
        return Err(InstallError::AlreadyInstalled);
    }
    let identity = simulation.simulation_identity_bytes();
    let rules = if let Some(prepared) = app.world().get_resource::<PreparedBackend>() {
        if prepared.identity != identity {
            return Err(InstallError::Bind(DynamicError::DefinitionMismatch));
        }
        app.world_mut()
            .remove_resource::<PreparedBackend>()
            .expect("checked above")
            .rules
    } else {
        compile_backend(app, &simulation)?
    };
    let simulate_rules = phase_rule_indices(&rules, RulePhase::EngineSimulate);
    let reaction_rules = phase_rule_indices(&rules, RulePhase::EngineReaction);
    let dynamic =
        DynamicWorld::bind_compiled(app.world_mut(), &simulation).map_err(InstallError::Bind)?;
    let mut observe_specs = Vec::with_capacity(rules.len());
    for (index, rule) in rules.iter().enumerate() {
        let query = dynamic
            .rule_read_query(&rule.plan)
            .and_then(|query| query.with_world_exclusion_markers(app.world()))
            .map_err(InstallError::Query)?;
        observe_specs.push((index, rule.id.clone(), rule.phase, query));
    }
    let excluded_markers = observe_specs
        .first()
        .map(|(_, _, _, query)| query.frozen_exclusion_markers().to_vec())
        .unwrap_or_default();
    let rule_count = rules.len();
    if app.world().contains_resource::<Time<Fixed>>() {
        // MinimalPlugins 默认 64Hz；安装时显式对齐运行时固定步 60Hz。
        app.insert_resource(Time::<Fixed>::from_hz(f64::from(DEFAULT_FIXED_HZ)));
    }
    if !app.is_plugin_added::<EngineSetPlugin>() {
        app.add_plugins(EngineSetPlugin);
    }
    let simulate_indices = simulate_rules.clone();
    let reaction_indices = reaction_rules.clone();
    app.insert_resource(RuntimeData {
        dynamic: dynamic.clone(),
        rules: Arc::new(rules),
        simulate_rules: Arc::new(simulate_rules),
        reaction_rules: Arc::new(reaction_rules),
        budget,
        identity,
        excluded_markers,
    })
    .insert_resource(SimulationState::default())
    .insert_resource(SharedObservation::default())
    .insert_resource(HostRequestOutput::default())
    .init_resource::<RuleTrace>()
    .insert_resource(Frame {
        slots: (0..rule_count).map(|_| RuleSlot::new()).collect(),
    })
    .insert_resource(ObserveFrame::new(rule_count))
    .configure_sets(
        FixedUpdate,
        (
            RuntimeSet::SimulateObserve,
            RuntimeSet::SimulateEvaluate,
            RuntimeSet::SimulateCommit,
        )
            .chain(),
    )
    .configure_sets(
        FixedUpdate,
        (
            RuntimeSet::ReactionObserve,
            RuntimeSet::ReactionEvaluate,
            RuntimeSet::ReactionCommit,
        )
            .chain(),
    )
    .configure_sets(
        FixedUpdate,
        (
            RuntimeSet::SimulateObserve.in_set(EngineSet::Decision),
            RuntimeSet::SimulateEvaluate.in_set(EngineSet::Decision),
            RuntimeSet::SimulateCommit.in_set(EngineSet::Decision),
        ),
    )
    .configure_sets(
        FixedUpdate,
        (
            RuntimeSet::ReactionObserve.in_set(EngineSet::Reaction),
            RuntimeSet::ReactionEvaluate.in_set(EngineSet::Reaction),
            RuntimeSet::ReactionCommit.in_set(EngineSet::Reaction),
        ),
    )
    .add_systems(
        FixedUpdate,
        simulate_commit
            .in_set(RuntimeSet::SimulateCommit)
            .in_set(direct::Internal),
    )
    .add_systems(
        FixedUpdate,
        reaction_commit
            .in_set(RuntimeSet::ReactionCommit)
            .in_set(direct::Internal),
    );
    for (phase, indices) in [
        (RulePhase::EngineSimulate, &simulate_indices),
        (RulePhase::EngineReaction, &reaction_indices),
    ] {
        let observe = match phase {
            RulePhase::EngineSimulate => RuntimeSet::SimulateObserve,
            RulePhase::EngineReaction => RuntimeSet::ReactionObserve,
        };
        // 单规则由工厂合并观察工作；空阶段没有主体普查或规则观察。
        if indices.len() == 1 {
            continue;
        }
        let setup = match phase {
            RulePhase::EngineSimulate => simulate_observe,
            RulePhase::EngineReaction => reaction_observe,
        };
        if indices.is_empty() {
            app.add_systems(
                FixedUpdate,
                (move |world: &mut World| {
                    setup(world);
                    finish_observe(world, phase);
                })
                .in_set(observe)
                .in_set(direct::Internal),
            );
            continue;
        }
        app.add_systems(
            FixedUpdate,
            (
                setup.in_set(observe).in_set(ObservePhaseSet::Setup(phase)),
                validate_ids
                    .in_set(observe)
                    .in_set(ObservePhaseSet::Validate(phase)),
                (move |world: &mut World| finish_observe(world, phase))
                    .in_set(observe)
                    .in_set(ObservePhaseSet::Finish(phase)),
            ),
        );
        app.configure_sets(
            FixedUpdate,
            ObservePhaseSet::Setup(phase).before(ObservePhaseSet::Validate(phase)),
        );
        let validate = ObservePhaseSet::Validate(phase);
        if let Some(&first) = indices.first() {
            app.configure_sets(FixedUpdate, validate.before(RuleObserveSet(first)));
            for pair in indices.windows(2) {
                app.configure_sets(
                    FixedUpdate,
                    RuleObserveSet(pair[0]).before(RuleObserveSet(pair[1])),
                );
            }
            app.configure_sets(
                FixedUpdate,
                RuleObserveSet(*indices.last().expect("non-empty"))
                    .before(ObservePhaseSet::Finish(phase)),
            );
        } else {
            app.configure_sets(FixedUpdate, validate.before(ObservePhaseSet::Finish(phase)));
        }
    }
    for system in direct::make_systems(app.world_mut(), observe_specs) {
        app.add_systems(FixedUpdate, system);
    }
    if simulate_indices.len() <= 1 && reaction_indices.len() <= 1 {
        app.edit_schedule(FixedUpdate, |schedule| {
            schedule.add_build_pass(direct::CheckIsolation);
        });
    }
    fusion::install_phase(
        app,
        RulePhase::EngineSimulate,
        RuntimeSet::SimulateEvaluate,
        &simulate_indices,
    );
    fusion::install_phase(
        app,
        RulePhase::EngineReaction,
        RuntimeSet::ReactionEvaluate,
        &reaction_indices,
    );
    Ok(dynamic)
}

fn build_rule_runtimes(simulation: &CompiledSimulation, policy: EvalPolicy) -> Vec<RuleRuntime> {
    simulation
        .rules()
        .rules()
        .map(|plan| build_rule_runtime(plan, policy))
        .collect()
}

fn phase_rule_indices(rules: &[RuleRuntime], phase: RulePhase) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| (rule.phase == phase).then_some(index))
        .collect()
}

fn build_rule_runtime(plan: &RulePlan, policy: EvalPolicy) -> RuleRuntime {
    RuleRuntime {
        id: plan.id.clone(),
        priority: plan.priority,
        phase: plan.phase,
        query: plan.query.all.iter().map(|item| item.type_id).collect(),
        plan: plan.clone(),
        precompiled: policy.compile(plan),
        kernel: None,
    }
}

fn simulate_observe(world: &mut World) {
    if let Some(mut output) = world.get_resource_mut::<HostRequestOutput>() {
        output.clear();
    }
    world.resource_mut::<ObserveFrame>().deactivate();
    let candidate_tick = {
        let mut simulation_state = world.resource_mut::<SimulationState>();
        if simulation_state.fault().is_some()
            || simulation_state.in_step
            || (simulation_state.is_paused() && !simulation_state.step_authorized())
        {
            return;
        }
        let Some(candidate_tick) = simulation_state.tick.checked_add(1) else {
            simulation_state.in_step = true;
            simulation_state.set_fault(RuntimeFault::TickOverflow);
            trace::record_fault(world, &RuntimeFault::TickOverflow);
            return;
        };
        simulation_state.in_step = true;
        simulation_state.step_tick = Some(candidate_tick);
        simulation_state.simulate_done = false;
        simulation_state.step_evaluations = 0;
        simulation_state.step_commands = 0;
        candidate_tick
    };
    let _ = candidate_tick;
    let (max_evaluations, enforce_subjects) = {
        let runtime = world.resource::<RuntimeData>();
        (
            runtime.budget.max_evaluations,
            !runtime.simulate_rules.is_empty(),
        )
    };
    reset_frame(world);
    world
        .resource_mut::<ObserveFrame>()
        .begin_phase(max_evaluations, enforce_subjects);
    let mut observation = world.resource_mut::<SharedObservation>();
    observation.set(RulePhase::EngineSimulate, None);
    observation.set(RulePhase::EngineReaction, None);
}

fn reaction_observe(world: &mut World) {
    let start = {
        let simulation_state = world.resource::<SimulationState>();
        simulation_state.fault().is_none()
            && simulation_state.in_step
            && simulation_state.simulate_done
    };
    if !start {
        world.resource_mut::<ObserveFrame>().deactivate();
        return;
    }
    let (has_tick, base_evaluations) = {
        let simulation_state = world.resource::<SimulationState>();
        (
            simulation_state.step_tick.is_some(),
            simulation_state.step_evaluations,
        )
    };
    if !has_tick {
        world.resource_mut::<ObserveFrame>().deactivate();
        fail(
            world,
            RuntimeFault::Internal("reaction phase missing candidate tick"),
        );
        return;
    }
    let (max_evaluations, enforce_subjects) = {
        let runtime = world.resource::<RuntimeData>();
        (
            runtime.budget.max_evaluations,
            !runtime.reaction_rules.is_empty(),
        )
    };
    reset_frame(world);
    world.resource_mut::<ObserveFrame>().begin_phase(
        max_evaluations.saturating_sub(base_evaluations),
        enforce_subjects,
    );
    world
        .resource_mut::<SharedObservation>()
        .set(RulePhase::EngineReaction, None);
}

fn reset_frame(world: &mut World) {
    let mut frame = world.resource_mut::<Frame>();
    for slot in &mut frame.slots {
        slot.reset();
    }
}

fn finish_observe(world: &mut World, phase: RulePhase) {
    if !world.resource::<ObserveFrame>().is_active() {
        return;
    }
    let (rules, phase_rules) = {
        let runtime = world.resource::<RuntimeData>();
        (Arc::clone(&runtime.rules), runtime.phase_rules(phase))
    };
    let Some(tick) = world.resource::<SimulationState>().step_tick else {
        world.resource_mut::<ObserveFrame>().deactivate();
        fail(
            world,
            RuntimeFault::Internal("observe phase missing candidate tick"),
        );
        return;
    };
    let mut observations: Vec<RuleObservation> = (0..rules.len())
        .map(|_| RuleObservation::default())
        .collect();
    let mut fault = None;
    let consumed;
    {
        let mut frame = world.resource_mut::<ObserveFrame>();
        if let Some(error) = frame.identity_error.get().cloned() {
            fault = Some(error);
        } else {
            for &rule_index in phase_rules.iter() {
                let rule_id = rules
                    .get(rule_index)
                    .map_or_else(|| "unknown".to_string(), |rule| rule.id.clone());
                let Some(slot) = frame.slots.get_mut(rule_index) else {
                    fault = Some(RuntimeFault::Internal("observe slot missing"));
                    break;
                };
                match slot.take() {
                    Ok(observation) => {
                        let Some(target) = observations.get_mut(rule_index) else {
                            fault =
                                Some(RuntimeFault::Internal("observe rule index out of bounds"));
                            break;
                        };
                        *target = observation;
                    }
                    Err(SlotTakeError::Fault(error)) => {
                        fault = Some(error);
                        break;
                    }
                    Err(SlotTakeError::Duplicate) => {
                        fault = Some(RuntimeFault::DuplicatePublication { rule: rule_id });
                        break;
                    }
                    Err(SlotTakeError::Missing) => {
                        fault = Some(RuntimeFault::Internal("missing observation publication"));
                        break;
                    }
                }
            }
        }
        consumed = frame.take_consumed();
        frame.deactivate();
    }
    if let Some(fault) = fault {
        fail(world, fault);
        return;
    }
    {
        let mut state = world.resource_mut::<SimulationState>();
        state.step_evaluations = state.step_evaluations.saturating_add(consumed);
    }
    world.resource_mut::<SharedObservation>().set(
        phase,
        Some(Arc::new(ObservationSnapshot {
            tick,
            rules: observations,
        })),
    );
}

fn validate_ids(ids: Query<&StableEntityId>, frame: Res<ObserveFrame>, data: Res<RuntimeData>) {
    validate_identity_census(&ids, &frame, &data);
}

fn validate_identity_census(
    ids: &Query<&StableEntityId>,
    frame: &ObserveFrame,
    data: &RuntimeData,
) {
    if !frame.is_active() || frame.is_halted() || !frame.enforces_subjects() {
        return;
    }
    let limit = data.budget.max_subjects;
    // 常见的单调 ID 流按表归约。异常和超限仍按原始查询顺序定位首错。
    if ids.iter().len() <= limit {
        if let Ok(mut chunks) = ids.contiguous_iter() {
            let mut last = 0;
            if chunks.all(|chunk| {
                let valid = crate::identity::strictly_increasing(chunk, last);
                if let Some(id) = chunk.last() {
                    last = id.0;
                }
                valid
            }) {
                return;
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut previous = 0;
    let mut count = 0usize;
    for identifier in ids {
        count = count.saturating_add(1);
        if identifier.0 == 0 {
            frame.halt_with_identity(RuntimeFault::IdentityZero);
            return;
        }
        if identifier.0 <= previous && seen.is_empty() {
            seen.reserve(ids.iter().len().min(limit));
            seen.extend(ids.iter().take(count - 1).map(|id| id.0));
        }
        previous = identifier.0;
        if !seen.is_empty() && !seen.insert(identifier.0) {
            frame.halt_with_identity(RuntimeFault::IdentityDuplicate {
                stable_id: identifier.0,
            });
            return;
        }
        if count > limit {
            frame.halt_with_identity(RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Observe,
                resource: "subjects",
                limit,
                actual: count,
            });
            return;
        }
    }
}

fn observe_rule(
    index: usize,
    rule_id: &str,
    max_evaluations: usize,
    param: &RuleReadParam<'_, '_>,
    frame: &ObserveFrame,
    direct: bool,
) {
    if !frame.is_active() || frame.is_halted() {
        return;
    }
    let remaining = frame.remaining();
    let read = if direct {
        param.matched_len().and_then(|count| {
            if count > remaining {
                Err(DynamicError::QueryBudgetExceeded { limit: remaining })
            } else {
                Ok(RuleObservation {
                    direct_count: Some(count),
                    ..Default::default()
                })
            }
        })
    } else {
        param
            .read_batch_bounded(remaining)
            .map(|batch| RuleObservation {
                batch,
                direct_count: None,
            })
    };
    let result = match read {
        Ok(observation) => {
            let batch = &observation.batch;
            let identity = batch
                .keys
                .iter()
                .find(|(component, _)| *component == crate::definition::ENGINE_IDENTITY_TYPE_ID);
            if let (Some(&(component_id, field_id)), Some(&(stable_id, _, _))) =
                (identity, batch.subjects.first())
            {
                Err(RuntimeFault::UnsupportedValue {
                    rule: rule_id.to_string(),
                    stable_id: stable_id.0,
                    field: FieldKey {
                        component_id,
                        field_id,
                    },
                })
            } else {
                frame.consume(observation.direct_count.unwrap_or(batch.subjects.len()));
                Ok(observation)
            }
        }
        Err(DynamicError::QueryBudgetExceeded { .. }) => Err(RuntimeFault::BudgetExceeded {
            stage: RuntimeStage::Observe,
            resource: "evaluations",
            limit: max_evaluations,
            actual: max_evaluations.saturating_add(1),
        }),
        Err(DynamicError::InvalidStableEntityId) => Err(RuntimeFault::IdentityZero),
        Err(DynamicError::DuplicateStableEntityId(identifier)) => {
            Err(RuntimeFault::IdentityDuplicate {
                stable_id: identifier.0,
            })
        }
        Err(error) => Err(dynamic_fault(
            RuntimeStage::Observe,
            Some(rule_id),
            None,
            error,
        )),
    };
    match result {
        Ok(observation) => {
            if let Some(slot) = frame.slots.get(index) {
                slot.publish(Ok(observation));
            } else {
                frame.halted.store(true, Ordering::Release);
            }
        }
        Err(fault) => {
            frame.halted.store(true, Ordering::Release);
            if let Some(slot) = frame.slots.get(index) {
                slot.publish(Err(fault));
            }
        }
    }
}

fn dynamic_fault(
    stage: RuntimeStage,
    rule: Option<&str>,
    stable_id: Option<u64>,
    error: DynamicError,
) -> RuntimeFault {
    RuntimeFault::Dynamic {
        stage,
        rule: rule.map(str::to_string),
        stable_id,
        error,
    }
}

fn evaluate_rule_at(
    rule_index: usize,
    phase: RulePhase,
    data: &RuntimeData,
    observation: &SharedObservation,
    state: &SimulationState,
) -> Result<RulePublication, RuntimeFault> {
    let snapshot = observation
        .get(phase)
        .ok_or(RuntimeFault::MissingObservation)?;
    let rule = data
        .rules
        .get(rule_index)
        .ok_or(RuntimeFault::Internal("rule index out of bounds"))?;
    let observed = &snapshot
        .rules
        .get(rule_index)
        .ok_or(RuntimeFault::Internal("observation rule mismatch"))?
        .batch;
    evaluate_batch(
        rule_index,
        rule,
        observed,
        snapshot.tick,
        state,
        data.budget,
    )
}

fn evaluate_batch(
    rule_index: usize,
    rule: &RuleRuntime,
    observed: &RuleReadBatch,
    tick: u64,
    state: &SimulationState,
    budget: Budget,
) -> Result<RulePublication, RuntimeFault> {
    let mut subjects = Vec::with_capacity(observed.subjects.len());
    let mut actions = ActionResult::default();
    let mut scratch = rule.precompiled.as_ref().map(PrecompiledRule::scratch);
    let mut timers = state.timers(&rule.id).peekable();
    for &(StableEntityId(stable_id), entity, offset) in &observed.subjects {
        // 两路均按稳定 ID 升序，跳过已移除主体，避免每主体查树。
        while timers.peek().is_some_and(|(id, _)| *id < stable_id) {
            timers.next();
        }
        let active = timers
            .next_if(|(id, _)| *id == stable_id)
            .map(|(_, active)| active);
        let writes_start = actions.writes.len();
        let requests_start = actions.requests.len();
        let read = |address: &crate::definition::FieldAddress| {
            let slot = observed
                .keys
                .binary_search(&(address.component_id, address.field_id))
                .ok()?;
            field_value(observed.values[offset + slot])
        };
        let next_active = match (rule.precompiled.as_ref(), scratch.as_mut()) {
            (Some(compiled), Some(scratch)) => compiled.evaluate_slots(
                rule.kernel.as_ref(),
                tick,
                active,
                compiled.addresses().map(read),
                scratch,
                &mut actions,
            ),
            #[cfg(any(test, feature = "validation"))]
            _ => super::eval::evaluate_into(&rule.plan, tick, active, read, &mut actions),
            #[cfg(not(any(test, feature = "validation")))]
            _ => Err(EvalError::InvalidTriggerState),
        }
        .map_err(|error| RuntimeFault::Evaluation {
            rule: rule.id.clone(),
            stable_id,
            error,
        })?;
        let command_count = actions.writes.len().saturating_add(actions.requests.len());
        let total = state.step_commands.saturating_add(command_count);
        if total > budget.max_commands {
            return Err(RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Evaluate,
                resource: "commands",
                limit: budget.max_commands,
                actual: total,
            });
        }
        subjects.push(SubjectOutcome {
            stable_id,
            entity,
            next_active,
            writes: writes_start..actions.writes.len(),
            requests: requests_start..actions.requests.len(),
        });
    }
    Ok(RulePublication {
        column: None,
        rule_index,
        tick,
        subjects,
        actions,
    })
}

struct MergedWrite<'a> {
    rule_index: usize,
    subject: &'a SubjectOutcome,
    write: &'a WriteIntent,
}

struct MergedRequest<'a> {
    rule_index: usize,
    subject: &'a SubjectOutcome,
    request: &'a HostRequestIntent,
}

fn simulate_commit(world: &mut World) {
    commit_phase(world, RulePhase::EngineSimulate);
}

fn reaction_commit(world: &mut World) {
    commit_phase(world, RulePhase::EngineReaction);
}

fn commit_phase(world: &mut World, phase: RulePhase) {
    let should_run = {
        let simulation_state = world.resource::<SimulationState>();
        if simulation_state.fault().is_some() {
            false
        } else {
            match phase {
                RulePhase::EngineSimulate => {
                    simulation_state.in_step && !simulation_state.simulate_done
                }
                RulePhase::EngineReaction => {
                    simulation_state.in_step && simulation_state.simulate_done
                }
            }
        }
    };
    if !should_run {
        return;
    }
    let pending = trace::prepare_commit(world, phase);
    match run_commit(world, phase) {
        Ok(()) => trace::finish_commit(world, pending, Ok(())),
        Err(fault) => {
            trace::finish_commit(world, pending, Err(&fault));
            fail(world, fault);
        }
    }
}

fn run_commit(world: &mut World, phase: RulePhase) -> Result<(), RuntimeFault> {
    let (rules, dynamic, budget, phase_rules, base_commands, expected_tick) = {
        let runtime = world.resource::<RuntimeData>();
        let simulation_state = world.resource::<SimulationState>();
        let phase_rules = match phase {
            RulePhase::EngineSimulate => Arc::clone(&runtime.simulate_rules),
            RulePhase::EngineReaction => Arc::clone(&runtime.reaction_rules),
        };
        (
            Arc::clone(&runtime.rules),
            runtime.dynamic.clone(),
            runtime.budget,
            phase_rules,
            simulation_state.step_commands,
            simulation_state.step_tick,
        )
    };
    let snapshot = world
        .resource::<SharedObservation>()
        .get(phase)
        .cloned()
        .ok_or(RuntimeFault::MissingObservation)?;
    if expected_tick != Some(snapshot.tick) {
        return Err(RuntimeFault::StaleObservation {
            expected_tick,
            actual_tick: snapshot.tick,
        });
    }
    let taken: Vec<Result<RulePublication, RuntimeFault>> = {
        let mut frame = world.resource_mut::<Frame>();
        phase_rules
            .iter()
            .map(|&rule_index| {
                let slot = frame
                    .slots
                    .get_mut(rule_index)
                    .ok_or(RuntimeFault::Internal("frame slot missing"))?;
                slot.take().map_err(|error| match error {
                    SlotTakeError::Missing => RuntimeFault::MissingPublication {
                        rule: rules[rule_index].id.clone(),
                    },
                    SlotTakeError::Duplicate => RuntimeFault::DuplicatePublication {
                        rule: rules[rule_index].id.clone(),
                    },
                    SlotTakeError::Fault(fault) => fault,
                })
            })
            .collect()
    };
    let mut publications = Vec::with_capacity(taken.len());
    for item in taken {
        publications.push(item?);
    }
    for publication in &publications {
        if publication.tick != snapshot.tick {
            return Err(RuntimeFault::StalePublication {
                rule: rules[publication.rule_index].id.clone(),
                expected_tick: snapshot.tick,
                actual_tick: publication.tick,
            });
        }
    }
    if let [publication] = publications.as_slice() {
        if let Some(column) = &publication.column {
            let rule = &rules[publication.rule_index].id;
            let commands = base_commands.saturating_add(column.writes);
            if commands > budget.max_commands {
                return Err(RuntimeFault::BudgetExceeded {
                    stage: RuntimeStage::Commit,
                    resource: "commands",
                    limit: budget.max_commands,
                    actual: commands,
                });
            }
            column.commit(world, &dynamic, rule)?;
            finish_phase(
                &mut world.resource_mut::<SimulationState>(),
                phase,
                snapshot.tick,
                commands,
            );
            world
                .resource_mut::<HostRequestOutput>()
                .set(phase, Vec::new());
            return Ok(());
        }
    }
    let counts = count_commands(&publications, base_commands, budget.max_commands)?;
    // 每条规则唯一，主体在观察时已经排序。只排列规则批次，无需重排每个主体。
    publications.sort_unstable_by_key(|publication| {
        let rule = &rules[publication.rule_index];
        (Reverse(rule.priority), rule.id.as_str())
    });
    let mut writes = Vec::with_capacity(counts.writes);
    let mut requests = Vec::with_capacity(counts.requests);
    for publication in &publications {
        for subject in &publication.subjects {
            if world.get::<StableEntityId>(subject.entity).map(|id| id.0) != Some(subject.stable_id)
            {
                return Err(RuntimeFault::StaleSubject {
                    stable_id: subject.stable_id,
                });
            }
            for write in &publication.actions.writes[subject.writes.clone()] {
                writes.push(MergedWrite {
                    rule_index: publication.rule_index,
                    subject,
                    write,
                });
            }
            for request in &publication.actions.requests[subject.requests.clone()] {
                requests.push(MergedRequest {
                    rule_index: publication.rule_index,
                    subject,
                    request,
                });
            }
        }
    }
    validate_write_targets(&rules, &publications, &writes)?;
    apply_writes(world, &rules, &writes, &dynamic)?;
    let records: Vec<HostRequestRecord> = requests
        .iter()
        .map(|item| HostRequestRecord {
            stable_id: item.subject.stable_id,
            rule_id: rules[item.rule_index].id.clone(),
            phase: item.request.phase,
            action_index: item.request.action_index,
            op: item.request.op.clone(),
            version: item.request.version,
            argument: item.request.argument,
            tick: snapshot.tick,
        })
        .collect();
    {
        let mut state = world.resource_mut::<SimulationState>();
        for publication in &publications {
            let rule_id = &rules[publication.rule_index].id;
            state.replace_active(rule_id, &publication.subjects);
        }
        finish_phase(
            &mut state,
            phase,
            snapshot.tick,
            base_commands.saturating_add(counts.total),
        );
    }
    world
        .resource_mut::<HostRequestOutput>()
        .set(phase, records);
    Ok(())
}

fn finish_phase(state: &mut SimulationState, phase: RulePhase, tick: u64, commands: usize) {
    state.step_commands = commands;
    match phase {
        RulePhase::EngineSimulate => state.simulate_done = true,
        RulePhase::EngineReaction => {
            state.tick = tick;
            state.in_step = false;
            state.simulate_done = false;
            state.step_tick = None;
        }
    }
}

impl ColumnPublication {
    fn commit(
        &self,
        world: &mut World,
        dynamic: &DynamicWorld,
        rule: &str,
    ) -> Result<(), RuntimeFault> {
        let selected = &self.selected[..self.matches];
        let outputs = &self.outputs[..self.writes];
        let committed = if let Some(key) = self.current {
            dynamic.commit_current_table(world, key, (self.ty, self.field), selected, outputs)
        } else {
            dynamic.try_column_commit(
                world,
                &self.entities,
                &self.ids,
                (self.ty, self.field),
                selected,
                outputs,
            )
        };
        #[cfg(any(test, feature = "validation"))]
        if committed {
            let mut counters = world.get_resource_or_init::<ColumnCommits>();
            counters.batches = counters.batches.wrapping_add(1);
            counters.writes = counters.writes.wrapping_add(outputs.len());
            counters.immediate = counters
                .immediate
                .wrapping_add(usize::from(self.current.is_some()));
        }
        if !committed {
            if let Some((first, len)) = self.current {
                // 不常见组件宽度仍走逐条事务，行映射来自当前独占调用的同一张表。
                let table = world
                    .entities()
                    .get_spawned(first)
                    .ok()
                    .and_then(|location| world.storages().tables.get(location.table_id))
                    .filter(|table| table.entities().len() == len)
                    .ok_or(RuntimeFault::Internal("exclusive table missing"))?;
                let entities = table.entities().to_vec();
                dynamic
                    .commit_fields(
                        world,
                        outputs.iter().enumerate().map(|(i, &v)| {
                            (
                                entities[selected[i] as usize],
                                self.ty,
                                self.field,
                                FieldValue::I32(v),
                            )
                        }),
                    )
                    .map_err(|(i, error)| {
                        dynamic_fault(
                            RuntimeStage::Commit,
                            Some(rule),
                            selected
                                .get(i)
                                .and_then(|&row| {
                                    world.get::<StableEntityId>(entities[row as usize])
                                })
                                .map(|id| id.0),
                            error,
                        )
                    })?;
            } else {
                // 表在阶段之间迁移时仍按原实体逐一验证，保留首错与回滚语义。
                for (&entity, &id) in self.entities.iter().zip(&self.ids) {
                    if world.get::<StableEntityId>(entity) != Some(&id) {
                        return Err(RuntimeFault::StaleSubject { stable_id: id.0 });
                    }
                }
                dynamic
                    .commit_fields(
                        world,
                        outputs.iter().enumerate().map(|(i, &v)| {
                            (
                                self.entities[selected[i] as usize],
                                self.ty,
                                self.field,
                                FieldValue::I32(v),
                            )
                        }),
                    )
                    .map_err(|(i, error)| {
                        dynamic_fault(
                            RuntimeStage::Commit,
                            outputs.get(i).map(|_| rule),
                            selected
                                .get(i)
                                .filter(|_| !outputs.is_empty())
                                .map(|&row| self.ids[row as usize].0),
                            error,
                        )
                    })?;
            }
        }
        let mut state = world.resource_mut::<SimulationState>();
        if let Some(Timers::Uniform { ids, next }) = state.active.get_mut(rule) {
            if self.old.is_some() && ids.len() == selected.len() {
                *next = self.next;
                return Ok(());
            }
        }
        if !selected.is_empty() || state.active.contains_key(rule) {
            let ids = selected
                .iter()
                .map(|&row| self.ids[row as usize].0)
                .collect();
            state.active.insert(
                rule.to_owned(),
                Timers::Uniform {
                    ids,
                    next: self.next,
                },
            );
        }
        Ok(())
    }
}

struct CommandCounts {
    total: usize,
    writes: usize,
    requests: usize,
}

fn count_commands(
    publications: &[RulePublication],
    base: usize,
    limit: usize,
) -> Result<CommandCounts, RuntimeFault> {
    if base > limit {
        return Err(RuntimeFault::BudgetExceeded {
            stage: RuntimeStage::Commit,
            resource: "commands",
            limit,
            actual: base,
        });
    }
    let mut writes = 0usize;
    let mut requests = 0usize;
    for publication in publications {
        let next_writes = writes.saturating_add(publication.actions.writes.len());
        let next_requests = requests.saturating_add(publication.actions.requests.len());
        if base
            .saturating_add(next_writes)
            .saturating_add(next_requests)
            <= limit
        {
            writes = next_writes;
            requests = next_requests;
            continue;
        }
        // 仅超限批次需要逐主体确定首次越界的实际命令数。
        for subject in &publication.subjects {
            writes = writes.saturating_add(subject.writes.len());
            requests = requests.saturating_add(subject.requests.len());
            let total = base.saturating_add(writes).saturating_add(requests);
            if total > limit {
                return Err(RuntimeFault::BudgetExceeded {
                    stage: RuntimeStage::Commit,
                    resource: "commands",
                    limit,
                    actual: total,
                });
            }
        }
    }
    Ok(CommandCounts {
        total: writes.saturating_add(requests),
        writes,
        requests,
    })
}

fn validate_write_targets(
    rules: &[RuleRuntime],
    publications: &[RulePublication],
    writes: &[MergedWrite<'_>],
) -> Result<(), RuntimeFault> {
    if writes.len() < 2 {
        return Ok(());
    }
    // 每条规则对每个稳定主体只求值一次。仅当多个动作可写同一字段时才需逐命令判重。
    let mut destinations = std::collections::HashSet::new();
    let may_overlap = publications.iter().any(|publication| {
        rules[publication.rule_index]
            .plan
            .actions
            .iter()
            .any(|action| {
                matches!(action, crate::definition::ActionPlan::StepTowardI32 { write, .. }
                if !destinations.insert((write.component_id, write.field_id)))
            })
    });
    if may_overlap {
        let mut targets = std::collections::HashSet::with_capacity(writes.len());
        for write in writes {
            let key = (
                write.subject.stable_id,
                write.write.component_id,
                write.write.field_id,
            );
            if !targets.insert(key) {
                return Err(RuntimeFault::DuplicateWrite {
                    stable_id: write.subject.stable_id,
                    component_id: write.write.component_id,
                    field_id: write.write.field_id,
                });
            }
        }
    }
    Ok(())
}

fn apply_writes(
    world: &mut World,
    rules: &[RuleRuntime],
    writes: &[MergedWrite<'_>],
    dynamic: &DynamicWorld,
) -> Result<(), RuntimeFault> {
    dynamic
        .commit_fields(
            world,
            writes.iter().map(|item| {
                (
                    item.subject.entity,
                    item.write.component_id,
                    item.write.field_id,
                    item.write.value,
                )
            }),
        )
        .map_err(|(index, error)| {
            let item = writes.get(index);
            dynamic_fault(
                RuntimeStage::Commit,
                item.map(|item| rules[item.rule_index].id.as_str()),
                item.map(|item| item.subject.stable_id),
                error,
            )
        })
}

fn fail(world: &mut World, fault: RuntimeFault) {
    trace::record_fault(world, &fault);
    if let Some(mut output) = world.get_resource_mut::<HostRequestOutput>() {
        output.clear();
    }
    if let Some(mut frame) = world.get_resource_mut::<ObserveFrame>() {
        frame.deactivate();
    }
    world.resource_mut::<SimulationState>().set_fault(fault);
}

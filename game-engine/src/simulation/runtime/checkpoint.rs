//! PR6 逻辑快照：从已安装的健康运行时捕获 global 快照，并在全新候选 App 中恢复。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bevy::ecs::component::ComponentId;
use bevy::prelude::{App, MinimalPlugins, Time, World};
use bevy::time::Fixed;

use super::{
    install, Budget, InstallError, RuleRuntime, RuntimeData, RuntimeFault, SimulationState,
};
use crate::definition::{CompiledSimulation, RulePlan, TriggerPlan, ENGINE_IDENTITY_TYPE_ID};
use crate::dynamic::{DynamicWorld, PersistError};
use crate::identity::{StableEntityId, StableIdAllocator};
use crate::ids::StableTypeId;
use crate::rules::Active;
use crate::sim::DEFAULT_FIXED_HZ;
use crate::snapshot::{EntitySnapshot, GlobalSnapshot, RuleEntered, RuleTimer, SnapshotError};

/// 逻辑快照捕获/恢复错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    NotInstalled,
    StepInProgress,
    Fault(RuntimeFault),
    FixedRateMismatch {
        expected_hz: u32,
    },
    Snapshot(SnapshotError),
    Persist(PersistError),
    Install(InstallError),
    DefinitionMismatch,
    BudgetExceeded {
        resource: &'static str,
        limit: usize,
        actual: usize,
    },
    InvalidState(String),
    UnknownTimerRule {
        rule: String,
    },
    MissingTimerEntity {
        entity: u64,
        rule: String,
    },
    TimerRemainingOutOfRange {
        entity: u64,
        rule: String,
        remaining: u32,
        interval: u32,
    },
    TimerSubjectMismatch {
        entity: u64,
        rule: String,
        component: StableTypeId,
    },
    TimerTriggerMismatch {
        entity: u64,
        rule: String,
    },
    UnknownEnteredRule {
        rule: String,
    },
    MissingEnteredEntity {
        entity: u64,
        rule: String,
    },
    EnteredTriggerMismatch {
        entity: u64,
        rule: String,
    },
    EnteredSubjectMismatch {
        entity: u64,
        rule: String,
        component: StableTypeId,
    },
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled => write!(f, "simulation runtime is not installed"),
            Self::StepInProgress => write!(f, "cannot capture in the middle of a fixed step"),
            Self::Fault(fault) => write!(f, "runtime is faulted: {fault}"),
            Self::FixedRateMismatch { expected_hz } => {
                write!(f, "fixed rate must be {expected_hz} Hz")
            }
            Self::Snapshot(error) => write!(f, "invalid snapshot: {error}"),
            Self::Persist(error) => write!(f, "entity snapshot error: {error}"),
            Self::Install(error) => write!(f, "candidate install failed: {error}"),
            Self::DefinitionMismatch => write!(f, "snapshot definition identity mismatch"),
            Self::BudgetExceeded {
                resource,
                limit,
                actual,
            } => write!(f, "restore budget exceeded: {resource} {actual} > {limit}"),
            Self::InvalidState(message) => write!(f, "invalid simulation state: {message}"),
            Self::UnknownTimerRule { rule } => write!(f, "timer references unknown rule {rule}"),
            Self::MissingTimerEntity { entity, rule } => {
                write!(f, "rule {rule} timer references missing entity {entity}")
            }
            Self::TimerRemainingOutOfRange {
                entity,
                rule,
                remaining,
                interval,
            } => write!(
                f,
                "rule {rule} entity {entity} remaining {remaining} outside 1..={interval}"
            ),
            Self::TimerSubjectMismatch {
                entity,
                rule,
                component,
            } => write!(
                f,
                "rule {rule} timer subject {entity} lacks query component {component}"
            ),
            Self::TimerTriggerMismatch { entity, rule } => write!(
                f,
                "rule {rule} entity {entity} has timer state for a non-interval trigger"
            ),
            Self::UnknownEnteredRule { rule } => {
                write!(f, "entered state references unknown rule {rule}")
            }
            Self::MissingEnteredEntity { entity, rule } => {
                write!(
                    f,
                    "rule {rule} entered state references missing entity {entity}"
                )
            }
            Self::EnteredTriggerMismatch { entity, rule } => write!(
                f,
                "rule {rule} entity {entity} has entered state for a non-on_enter trigger"
            ),
            Self::EnteredSubjectMismatch {
                entity,
                rule,
                component,
            } => write!(
                f,
                "rule {rule} entered subject {entity} lacks query component {component}"
            ),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<SnapshotError> for CheckpointError {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

impl From<PersistError> for CheckpointError {
    fn from(error: PersistError) -> Self {
        Self::Persist(error)
    }
}

impl From<InstallError> for CheckpointError {
    fn from(error: InstallError) -> Self {
        Self::Install(error)
    }
}

/// 在健康、完整固定步提交边界捕获 global 逻辑快照；暂停状态允许保存。
///
/// 只保存常驻实体（稳定 ID 与持久动态组件）、稳定 ID 发号器、剩余规则计时与
/// 安装时缓存的模拟定义身份；不创建或读取任何 World 之外的持久状态。
pub fn capture(world: &World) -> Result<GlobalSnapshot, CheckpointError> {
    let runtime = world
        .get_resource::<RuntimeData>()
        .ok_or(CheckpointError::NotInstalled)?;
    let state = world
        .get_resource::<SimulationState>()
        .ok_or(CheckpointError::NotInstalled)?;
    if let Some(fault) = state.fault() {
        return Err(CheckpointError::Fault(fault.clone()));
    }
    if state.in_step {
        return Err(CheckpointError::StepInProgress);
    }
    check_fixed_rate(world)?;

    let entities = runtime
        .dynamic
        .capture_entities(world)
        .map_err(CheckpointError::Persist)?;
    let excluded = excluded_stable_ids(world, &runtime.excluded_markers);
    check_work_budget(
        runtime.budget,
        runtime.rules.iter().map(|rule| &rule.plan),
        runtime.rules.len(),
        &entities,
        &excluded,
    )?;
    let next_entity_id = world
        .get_resource::<StableIdAllocator>()
        .map_or(1, StableIdAllocator::next_id);
    let entities_by_id: BTreeMap<u64, &EntitySnapshot> = entities
        .iter()
        .map(|entity| (entity.id.0, entity))
        .collect();
    let rules_by_id: BTreeMap<&str, &RuleRuntime> = runtime
        .rules
        .iter()
        .map(|rule| (rule.id.as_str(), rule))
        .collect();

    let mut active_entries: Vec<(u64, &String, Active)> = Vec::new();
    for (rule_id, entries) in &state.active {
        for (stable_id, active) in entries.iter() {
            active_entries.push((stable_id, rule_id, active));
        }
    }
    active_entries
        .sort_by(|left, right| (left.0, left.1.as_str()).cmp(&(right.0, right.1.as_str())));
    let mut rule_timers = Vec::new();
    let mut entered = Vec::new();
    for (stable_id, rule_id, active) in active_entries {
        let Some(entity) = entities_by_id.get(&stable_id) else {
            return Err(CheckpointError::InvalidState(format!(
                "rule state references missing entity {stable_id}"
            )));
        };
        {
            let Some(rule) = rules_by_id.get(rule_id.as_str()) else {
                return Err(CheckpointError::InvalidState(format!(
                    "rule state references unknown rule {rule_id}"
                )));
            };
            if let Some(component) = missing_query_component(entity, rule.query.iter().copied()) {
                return Err(CheckpointError::InvalidState(format!(
                    "rule {rule_id} subject {stable_id} lacks query component {component}"
                )));
            }
            match (active, &rule.plan.trigger) {
                (Active::Due(due), TriggerPlan::Interval { ticks }) => {
                    let remaining = due
                        .checked_sub(state.tick)
                        .filter(|&remaining| remaining > 0)
                        .ok_or_else(|| {
                            CheckpointError::InvalidState(format!(
                                "rule {rule_id} entity {stable_id} has invalid due tick {due} at {}",
                                state.tick
                            ))
                        })?;
                    if remaining > u64::from(*ticks) {
                        return Err(CheckpointError::InvalidState(format!(
                            "rule {rule_id} entity {stable_id} remaining {remaining} exceeds interval {ticks}"
                        )));
                    }
                    let remaining_ticks = u32::try_from(remaining).map_err(|_| {
                        CheckpointError::InvalidState(format!(
                            "rule {rule_id} entity {stable_id} remaining overflow"
                        ))
                    })?;
                    rule_timers.push(RuleTimer {
                        entity: StableEntityId(stable_id),
                        rule: rule_id.clone(),
                        remaining_ticks,
                    });
                }
                (Active::Entered, TriggerPlan::OnEnter) => {
                    entered.push(RuleEntered {
                        entity: StableEntityId(stable_id),
                        rule: rule_id.clone(),
                    });
                }
                (Active::Due(_), TriggerPlan::OnEnter) => {
                    return Err(CheckpointError::InvalidState(format!(
                        "rule {rule_id} entity {stable_id} has timer state for on_enter"
                    )));
                }
                (Active::Entered, TriggerPlan::Interval { .. }) => {
                    return Err(CheckpointError::InvalidState(format!(
                        "rule {rule_id} entity {stable_id} has entered state for interval"
                    )));
                }
            }
        }
    }

    let snapshot = GlobalSnapshot {
        tick: state.tick,
        fixed_hz: DEFAULT_FIXED_HZ,
        next_entity_id,
        definition: runtime.identity.clone(),
        modules: Vec::new(),
        entities,
        rule_timers,
        entered,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

/// 在全新候选 App 中恢复 global 逻辑快照；全部校验通过才返回可运行候选。
///
/// 候选 `App` 必须已完成宿主插件安装、`finish`/`cleanup`，且模拟处于全新空状态
/// （未步进、无故障、无任何激活状态）。任何校验失败都会丢弃整个候选。
pub fn restore_candidate(
    snapshot: &GlobalSnapshot,
    app: App,
) -> Result<(App, DynamicWorld), CheckpointError> {
    restore_candidate_with_order(
        snapshot,
        app,
        &[],
        None::<fn(&mut World) -> Result<(), String>>,
    )
}

/// 在全新候选 App 中恢复 global 逻辑快照，并让宿主指定的部分主体按给定相对次序
/// 占用本地 Entity；其余主体按稳定 ID 升序排在后面。
///
/// 复用 [`restore_candidate`] 的全部校验；`ordered` 预检拒绝零、重复或不存在于快照
/// 的主体。快照 `entities` 仍保持按稳定 ID 排序，不会被重排。
pub fn restore_candidate_ordered(
    snapshot: &GlobalSnapshot,
    app: App,
    ordered: &[StableEntityId],
) -> Result<(App, DynamicWorld), CheckpointError> {
    restore_candidate_with_order(
        snapshot,
        app,
        ordered,
        None::<fn(&mut World) -> Result<(), String>>,
    )
}

/// 受信宿主恢复：候选实体恢复后、最终预算校验前恢复真实宿主组件与标记。
///
/// 回调只接收候选 `World`，不能提交“跳过预算的稳定 ID 集合”；运行时只按安装时
/// 冻结的真实 `ComponentId` 检查候选 `World` 中的标记组件，未恢复标记的主体仍
/// 计入求值预算。普通 [`restore_candidate`] 路径保持无排除的严格校验。
pub fn restore_candidate_with_host<F>(
    snapshot: &GlobalSnapshot,
    app: App,
    restore_host: F,
) -> Result<(App, DynamicWorld), CheckpointError>
where
    F: FnOnce(&mut World) -> Result<(), String>,
{
    restore_candidate_with_order(snapshot, app, &[], Some(restore_host))
}

/// [`restore_candidate_with_host`] 的有序主体版本。
pub fn restore_candidate_ordered_with_host<F>(
    snapshot: &GlobalSnapshot,
    app: App,
    ordered: &[StableEntityId],
    restore_host: F,
) -> Result<(App, DynamicWorld), CheckpointError>
where
    F: FnOnce(&mut World) -> Result<(), String>,
{
    restore_candidate_with_order(snapshot, app, ordered, Some(restore_host))
}

/// 与 [`restore_candidate_ordered_with_host`] 相同，但直接在调用方现有 `App` 上恢复。
///
/// 供插件 `build` 阶段无法 `finish`/`cleanup` 或整体丢弃 `App` 的宿主复用；校验与恢复
/// 语义和 owned 版本完全一致，失败时不会回滚已修改的候选 `App`，调用方须整体丢弃。
pub fn restore_candidate_ordered_with_host_into<F>(
    snapshot: &GlobalSnapshot,
    app: &mut App,
    ordered: &[StableEntityId],
    restore_host: F,
) -> Result<DynamicWorld, CheckpointError>
where
    F: FnOnce(&mut World) -> Result<(), String>,
{
    restore_candidate_with_order_into(snapshot, app, ordered, Some(restore_host))
}

fn restore_candidate_with_order<F>(
    snapshot: &GlobalSnapshot,
    mut app: App,
    ordered: &[StableEntityId],
    restore_host: Option<F>,
) -> Result<(App, DynamicWorld), CheckpointError>
where
    F: FnOnce(&mut World) -> Result<(), String>,
{
    let dynamic = restore_candidate_with_order_into(snapshot, &mut app, ordered, restore_host)?;
    Ok((app, dynamic))
}

fn restore_candidate_with_order_into<F>(
    snapshot: &GlobalSnapshot,
    app: &mut App,
    ordered: &[StableEntityId],
    restore_host: Option<F>,
) -> Result<DynamicWorld, CheckpointError>
where
    F: FnOnce(&mut World) -> Result<(), String>,
{
    snapshot.validate()?;
    reject_modules(snapshot)?;
    if snapshot.fixed_hz != DEFAULT_FIXED_HZ {
        return Err(CheckpointError::FixedRateMismatch {
            expected_hz: DEFAULT_FIXED_HZ,
        });
    }
    check_fixed_rate(app.world())?;
    validate_ordered_subjects(snapshot, ordered)?;

    let (dynamic, active_entries, budget, rules, excluded_markers) = {
        let runtime = app
            .world()
            .get_resource::<RuntimeData>()
            .ok_or(CheckpointError::NotInstalled)?;
        let state = app
            .world()
            .get_resource::<SimulationState>()
            .ok_or(CheckpointError::NotInstalled)?;
        if let Some(fault) = state.fault() {
            return Err(CheckpointError::Fault(fault.clone()));
        }
        if !state_is_pristine(state) {
            return Err(CheckpointError::InvalidState(
                "candidate simulation state is not fresh".into(),
            ));
        }
        if snapshot.definition != runtime.identity {
            return Err(CheckpointError::DefinitionMismatch);
        }
        let budget = runtime.budget;
        let rules = runtime.rules.clone();
        let excluded_markers = runtime.excluded_markers.clone();
        if restore_host.is_none() {
            check_work_budget(
                budget,
                rules.iter().map(|rule| &rule.plan),
                rules.len(),
                &snapshot.entities,
                &BTreeSet::new(),
            )?;
        }
        let entities_by_id: BTreeMap<u64, &EntitySnapshot> = snapshot
            .entities
            .iter()
            .map(|entity| (entity.id.0, entity))
            .collect();
        let rules_by_id: BTreeMap<&str, &RulePlan> = rules
            .iter()
            .map(|rule| (rule.plan.id.as_str(), &rule.plan))
            .collect();
        let active_entries = validate_active_entries(snapshot, &rules_by_id, &entities_by_id)?;
        (
            runtime.dynamic.clone(),
            active_entries,
            budget,
            rules,
            excluded_markers,
        )
    };

    dynamic.restore_entities_ordered(app.world_mut(), snapshot, ordered)?;
    if let Some(restore_host) = restore_host {
        restore_host(app.world_mut()).map_err(|reason| {
            CheckpointError::InvalidState(format!("host restore failed: {reason}"))
        })?;
        let excluded = excluded_stable_ids(app.world(), &excluded_markers);
        check_work_budget(
            budget,
            rules.iter().map(|rule| &rule.plan),
            rules.len(),
            &snapshot.entities,
            &excluded,
        )?;
    }
    {
        let mut state = app.world_mut().resource_mut::<SimulationState>();
        state.tick = snapshot.tick;
        state.active.clear();
        for (entity, rule, active) in active_entries {
            state.set_active(entity, &rule, Some(active));
        }
    }
    Ok(dynamic)
}

/// 在全新候选 App 中恢复 global 逻辑快照；与 [`restore_candidate`] 共用同一验证逻辑。
///
/// 恢复直接写回剩余计时为绝对到期步，不重新判定规则条件（例如第 11 步已到达
/// 目标但仍有后续计时的情况会原样保留）。
pub fn restore(
    snapshot: &GlobalSnapshot,
    compiled: CompiledSimulation,
    budget: Budget,
) -> Result<(App, DynamicWorld), CheckpointError> {
    snapshot.validate()?;
    reject_modules(snapshot)?;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    let _ = install(&mut app, compiled, budget)?;
    app.finish();
    app.cleanup();
    restore_candidate(snapshot, app)
}

fn validate_ordered_subjects(
    snapshot: &GlobalSnapshot,
    ordered: &[StableEntityId],
) -> Result<(), CheckpointError> {
    let known: BTreeSet<u64> = snapshot.entities.iter().map(|entity| entity.id.0).collect();
    let mut seen = BTreeSet::new();
    for &id in ordered {
        if id.0 == 0 {
            return Err(CheckpointError::InvalidState(
                "ordered subject ID 0 is invalid".into(),
            ));
        }
        if !seen.insert(id.0) {
            return Err(CheckpointError::InvalidState(format!(
                "duplicate ordered subject {}",
                id.0
            )));
        }
        if !known.contains(&id.0) {
            return Err(CheckpointError::InvalidState(format!(
                "ordered subject {} is not in snapshot",
                id.0
            )));
        }
    }
    Ok(())
}

fn reject_modules(snapshot: &GlobalSnapshot) -> Result<(), CheckpointError> {
    if snapshot.modules.is_empty() {
        return Ok(());
    }
    Err(CheckpointError::InvalidState(format!(
        "snapshot contains {} module record(s); host must extract modules before restore",
        snapshot.modules.len()
    )))
}

fn state_is_pristine(state: &SimulationState) -> bool {
    state.tick == 0
        && !state.in_step
        && !state.step_authorized
        && state.step_tick.is_none()
        && !state.simulate_done
        && state.step_evaluations == 0
        && state.step_commands == 0
        && state
            .active
            .values()
            .all(|timers| timers.iter().next().is_none())
        && !state.is_paused()
}

fn validate_active_entries(
    snapshot: &GlobalSnapshot,
    rules_by_id: &BTreeMap<&str, &RulePlan>,
    entities_by_id: &BTreeMap<u64, &EntitySnapshot>,
) -> Result<Vec<(u64, String, Active)>, CheckpointError> {
    let mut active_entries =
        Vec::with_capacity(snapshot.rule_timers.len() + snapshot.entered.len());
    for timer in &snapshot.rule_timers {
        let Some(rule) = rules_by_id.get(timer.rule.as_str()) else {
            return Err(CheckpointError::UnknownTimerRule {
                rule: timer.rule.clone(),
            });
        };
        let Some(interval) = interval_ticks(rule) else {
            return Err(CheckpointError::TimerTriggerMismatch {
                entity: timer.entity.0,
                rule: timer.rule.clone(),
            });
        };
        if timer.remaining_ticks > interval {
            return Err(CheckpointError::TimerRemainingOutOfRange {
                entity: timer.entity.0,
                rule: timer.rule.clone(),
                remaining: timer.remaining_ticks,
                interval,
            });
        }
        let due = snapshot
            .tick
            .checked_add(u64::from(timer.remaining_ticks))
            .ok_or_else(|| CheckpointError::InvalidState("timer due tick overflow".into()))?;
        let Some(entity) = entities_by_id.get(&timer.entity.0) else {
            return Err(CheckpointError::MissingTimerEntity {
                entity: timer.entity.0,
                rule: timer.rule.clone(),
            });
        };
        if let Some(component) =
            missing_query_component(entity, rule.query.all.iter().map(|item| item.type_id))
        {
            return Err(CheckpointError::TimerSubjectMismatch {
                entity: timer.entity.0,
                rule: timer.rule.clone(),
                component,
            });
        }
        active_entries.push((timer.entity.0, timer.rule.clone(), Active::Due(due)));
    }
    for entry in &snapshot.entered {
        let Some(rule) = rules_by_id.get(entry.rule.as_str()) else {
            return Err(CheckpointError::UnknownEnteredRule {
                rule: entry.rule.clone(),
            });
        };
        if interval_ticks(rule).is_some() {
            return Err(CheckpointError::EnteredTriggerMismatch {
                entity: entry.entity.0,
                rule: entry.rule.clone(),
            });
        }
        let Some(entity) = entities_by_id.get(&entry.entity.0) else {
            return Err(CheckpointError::MissingEnteredEntity {
                entity: entry.entity.0,
                rule: entry.rule.clone(),
            });
        };
        if let Some(component) =
            missing_query_component(entity, rule.query.all.iter().map(|item| item.type_id))
        {
            return Err(CheckpointError::EnteredSubjectMismatch {
                entity: entry.entity.0,
                rule: entry.rule.clone(),
                component,
            });
        }
        active_entries.push((entry.entity.0, entry.rule.clone(), Active::Entered));
    }
    Ok(active_entries)
}

fn interval_ticks(rule: &RulePlan) -> Option<u32> {
    match &rule.trigger {
        TriggerPlan::Interval { ticks } => Some(*ticks),
        TriggerPlan::OnEnter => None,
    }
}

fn excluded_stable_ids(world: &World, markers: &[ComponentId]) -> BTreeSet<u64> {
    if markers.is_empty() {
        return BTreeSet::new();
    }
    let mut excluded = BTreeSet::new();
    for entity_ref in world.iter_entities() {
        if markers.iter().any(|&marker| entity_ref.contains_id(marker)) {
            if let Some(id) = entity_ref.get::<StableEntityId>().copied() {
                excluded.insert(id.0);
            }
        }
    }
    excluded
}

fn check_work_budget<'a>(
    budget: Budget,
    rules: impl Iterator<Item = &'a RulePlan>,
    rule_count: usize,
    entities: &[EntitySnapshot],
    excluded_subjects: &BTreeSet<u64>,
) -> Result<(), CheckpointError> {
    if rule_count == 0 {
        return Ok(());
    }
    if entities.len() > budget.max_subjects {
        return Err(CheckpointError::BudgetExceeded {
            resource: "subjects",
            limit: budget.max_subjects,
            actual: entities.len(),
        });
    }
    let mut evaluations = 0usize;
    for rule in rules {
        for entity in entities {
            if excluded_subjects.contains(&entity.id.0) {
                continue;
            }
            if missing_query_component(entity, rule.query.all.iter().map(|item| item.type_id))
                .is_none()
            {
                evaluations = evaluations.saturating_add(1);
                if evaluations > budget.max_evaluations {
                    return Err(CheckpointError::BudgetExceeded {
                        resource: "evaluations",
                        limit: budget.max_evaluations,
                        actual: evaluations,
                    });
                }
            }
        }
    }
    Ok(())
}

fn missing_query_component(
    entity: &EntitySnapshot,
    query: impl IntoIterator<Item = StableTypeId>,
) -> Option<StableTypeId> {
    query.into_iter().find(|&type_id| {
        type_id != ENGINE_IDENTITY_TYPE_ID
            && !entity
                .components
                .iter()
                .any(|component| component.type_id == type_id)
    })
}

fn check_fixed_rate(world: &World) -> Result<(), CheckpointError> {
    let expected = Time::<Fixed>::from_hz(f64::from(DEFAULT_FIXED_HZ)).timestep();
    if world
        .get_resource::<Time<Fixed>>()
        .is_some_and(|time| time.timestep() != expected)
    {
        return Err(CheckpointError::FixedRateMismatch {
            expected_hz: DEFAULT_FIXED_HZ,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::rules::{HostRequestArgument, HostRequestCapability, HostRequestShape};
    use crate::definition::{
        DeclarationFile, FieldId, FieldValue, HostAuthorization, RuleCapabilities, RulePhase,
    };
    use crate::ids::StableTypeId;
    use crate::modding::{preflight_api4, ManifestInput};
    use crate::sim::EngineSet;
    use crate::simulation::runtime::{
        state, HostRequestOutput, HostRequestRecord, RuntimeFault, RuntimeStage,
    };
    use crate::simulation::{pause, resume};
    use crate::snapshot::{FieldValue as SnapshotFieldValue, ModuleSnapshot};
    use bevy::ecs::schedule::IntoScheduleConfigs;
    use bevy::prelude::{Entity, FixedUpdate, MinimalPlugins};

    const ENGINE_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/lab/mod.json");
    const LAB_COMPONENTS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_RULES: &str = include_str!("../../../tests/fixtures/incubator/lab/rules/heat.jsonc");
    const LAB_VIEWS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    fn declaration_files() -> Vec<DeclarationFile> {
        vec![
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ]
    }

    fn compile_lab_rule_with(source: &str, capabilities: &RuleCapabilities) -> CompiledSimulation {
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", LAB_MANIFEST),
        ])
        .unwrap()
        .compile_simulation(
            &declaration_files(),
            &[DeclarationFile::new("lab", "rules/heat.jsonc", source)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            capabilities,
        )
        .unwrap()
    }

    fn compile_lab_rule(source: &str) -> CompiledSimulation {
        compile_lab_rule_with(source, &RuleCapabilities::with_core_ops())
    }

    fn incubator_simulation() -> CompiledSimulation {
        compile_lab_rule(LAB_RULES)
    }

    fn on_enter_simulation() -> CompiledSimulation {
        let source = LAB_RULES.replace(
            "\"kind\": \"interval\", \"ticks\": 5",
            "\"kind\": \"on_enter\"",
        );
        compile_lab_rule(&source)
    }

    fn empty_rules_simulation() -> CompiledSimulation {
        let manifest = r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc","data/prototypes.jsonc"]}"#;
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", manifest),
        ])
        .unwrap()
        .compile_simulation(
            &declaration_files(),
            &[],
            &[],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .unwrap()
    }

    fn host_with_dynamic(
        simulation: CompiledSimulation,
        budget: Budget,
    ) -> (App, DynamicWorld, StableEntityId) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, simulation, budget).unwrap();
        app.finish();
        app.cleanup();
        let (_entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        (app, dynamic, stable)
    }

    fn host(simulation: CompiledSimulation, budget: Budget) -> (App, StableEntityId) {
        let (app, _dynamic, stable) = host_with_dynamic(simulation, budget);
        (app, stable)
    }

    fn subject_entity(world: &World, stable: StableEntityId) -> Entity {
        world
            .iter_entities()
            .find_map(|entity| {
                (entity.get::<StableEntityId>() == Some(&stable)).then_some(entity.id())
            })
            .expect("按稳定身份查找主体")
    }

    fn snapshot_i32(
        snapshot: &GlobalSnapshot,
        component: StableTypeId,
        field: FieldId,
    ) -> Option<i32> {
        snapshot
            .entities
            .iter()
            .flat_map(|entity| &entity.components)
            .find(|part| part.type_id == component)
            .and_then(|part| part.fields.iter().find(|item| item.field_id == field))
            .and_then(|item| match item.value {
                SnapshotFieldValue::I32(value) => Some(value),
                _ => None,
            })
    }

    fn step(app: &mut App) {
        app.world_mut().run_schedule(FixedUpdate);
    }

    fn restore_error(
        snapshot: &GlobalSnapshot,
        simulation: CompiledSimulation,
        budget: Budget,
    ) -> CheckpointError {
        match restore(snapshot, simulation, budget) {
            Err(error) => error,
            Ok(_) => panic!("restore 应当失败"),
        }
    }

    const THERMAL: StableTypeId = StableTypeId::new(7001);
    const HEATER: StableTypeId = StableTypeId::new(7002);

    #[test]
    fn on_enter_fires_once_restores_without_retrigger_and_reenters_after_exit() {
        let (mut app, _dynamic, stable) =
            host_with_dynamic(on_enter_simulation(), Budget::default());

        step(&mut app);
        let snap1 = capture(app.world()).unwrap();
        assert_eq!(snap1.tick, 1);
        assert_eq!(snapshot_i32(&snap1, THERMAL, FieldId::new(1)), Some(20250));
        assert_eq!(
            snap1.entered,
            vec![RuleEntered {
                entity: stable,
                rule: "lab:heat".into()
            }]
        );
        assert!(snap1.rule_timers.is_empty());
        assert!(state(app.world()).unwrap().entered(stable.0, "lab:heat"));

        step(&mut app);
        let snap2 = capture(app.world()).unwrap();
        assert_eq!(snap2.tick, 2);
        assert_eq!(snapshot_i32(&snap2, THERMAL, FieldId::new(1)), Some(20250));
        assert_eq!(snap2.entered.len(), 1);

        let (mut restored, restored_dynamic) =
            restore(&snap2, on_enter_simulation(), Budget::default()).unwrap();
        let restored_entity = subject_entity(restored.world(), stable);
        assert!(state(restored.world())
            .unwrap()
            .entered(stable.0, "lab:heat"));
        step(&mut restored);
        let restored_snap = capture(restored.world()).unwrap();
        assert_eq!(restored_snap.tick, 3);
        assert_eq!(
            snapshot_i32(&restored_snap, THERMAL, FieldId::new(1)),
            Some(20250)
        );
        assert_eq!(
            restored_snap.entered,
            vec![RuleEntered {
                entity: stable,
                rule: "lab:heat".into()
            }]
        );

        restored_dynamic
            .write_field(
                restored.world_mut(),
                restored_entity,
                HEATER,
                FieldId::new(1),
                FieldValue::Bool(false),
            )
            .unwrap();
        step(&mut restored);
        let exited = capture(restored.world()).unwrap();
        assert_eq!(snapshot_i32(&exited, THERMAL, FieldId::new(1)), Some(20250));
        assert!(exited.entered.is_empty());
        assert!(!state(restored.world())
            .unwrap()
            .entered(stable.0, "lab:heat"));

        restored_dynamic
            .write_field(
                restored.world_mut(),
                restored_entity,
                HEATER,
                FieldId::new(1),
                FieldValue::Bool(true),
            )
            .unwrap();
        step(&mut restored);
        let reentered = capture(restored.world()).unwrap();
        assert_eq!(reentered.tick, 5);
        assert_eq!(
            snapshot_i32(&reentered, THERMAL, FieldId::new(1)),
            Some(20500)
        );
        assert_eq!(
            reentered.entered,
            vec![RuleEntered {
                entity: stable,
                rule: "lab:heat".into()
            }]
        );
        step(&mut restored);
        let cleared = capture(restored.world()).unwrap();
        assert!(cleared.entered.is_empty());
        assert_eq!(
            snapshot_i32(&cleared, THERMAL, FieldId::new(1)),
            Some(20500)
        );
    }

    #[test]
    fn restore_rejects_trigger_type_and_subject_ownership_mismatches() {
        let (mut enter_app, stable) = host(on_enter_simulation(), Budget::default());
        step(&mut enter_app);
        let entered = capture(enter_app.world()).unwrap();

        let mut timer_on_enter = entered.clone();
        timer_on_enter.entered.clear();
        timer_on_enter.rule_timers.push(RuleTimer {
            entity: stable,
            rule: "lab:heat".into(),
            remaining_ticks: 1,
        });
        assert!(matches!(
            restore_error(&timer_on_enter, on_enter_simulation(), Budget::default()),
            CheckpointError::TimerTriggerMismatch { .. }
        ));

        let mut entered_wrong_subject = entered.clone();
        for entity in &mut entered_wrong_subject.entities {
            entity.components.retain(|part| part.type_id != THERMAL);
        }
        assert!(matches!(
            restore_error(
                &entered_wrong_subject,
                on_enter_simulation(),
                Budget::default()
            ),
            CheckpointError::EnteredSubjectMismatch { .. }
        ));

        let (mut interval_app, interval_stable) = host(incubator_simulation(), Budget::default());
        step(&mut interval_app);
        let interval = capture(interval_app.world()).unwrap();
        let mut entered_on_interval = interval;
        entered_on_interval.rule_timers.clear();
        entered_on_interval.entered.push(RuleEntered {
            entity: interval_stable,
            rule: "lab:heat".into(),
        });
        assert!(matches!(
            restore_error(
                &entered_on_interval,
                incubator_simulation(),
                Budget::default()
            ),
            CheckpointError::EnteredTriggerMismatch { .. }
        ));
    }

    #[test]
    fn interval_trigger_still_roundtrips_timers_without_entered_state() {
        let (mut app, stable) = host(incubator_simulation(), Budget::default());
        step(&mut app);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.tick, 2);
        assert!(snapshot.entered.is_empty());
        assert_eq!(
            snapshot.rule_timers,
            vec![RuleTimer {
                entity: stable,
                rule: "lab:heat".into(),
                remaining_ticks: 4,
            }]
        );
        let (mut restored, _dynamic) =
            restore(&snapshot, incubator_simulation(), Budget::default()).unwrap();
        assert_eq!(
            state(restored.world()).unwrap().due(stable.0, "lab:heat"),
            Some(6)
        );
        assert!(!state(restored.world())
            .unwrap()
            .entered(stable.0, "lab:heat"));
        for _ in 0..4 {
            step(&mut restored);
        }
        let fired = capture(restored.world()).unwrap();
        assert_eq!(fired.tick, 6);
        assert_eq!(snapshot_i32(&fired, THERMAL, FieldId::new(1)), Some(20250));
        assert_eq!(fired.rule_timers[0].remaining_ticks, 5);
        assert!(fired.entered.is_empty());
    }

    #[test]
    fn checkpoint_work_budget_is_prechecked_and_empty_rules_match() {
        let (app, _) = host(incubator_simulation(), Budget::new(0, 10, 10));
        assert_eq!(
            capture(app.world()).unwrap_err(),
            CheckpointError::BudgetExceeded {
                resource: "subjects",
                limit: 0,
                actual: 1,
            }
        );

        let (app, _) = host(incubator_simulation(), Budget::new(1, 0, 10));
        assert_eq!(
            capture(app.world()).unwrap_err(),
            CheckpointError::BudgetExceeded {
                resource: "evaluations",
                limit: 0,
                actual: 1,
            }
        );

        let (mut app, _) = host(incubator_simulation(), Budget::default());
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(
            restore_error(&snapshot, incubator_simulation(), Budget::new(0, 10, 10)),
            CheckpointError::BudgetExceeded {
                resource: "subjects",
                limit: 0,
                actual: 1,
            }
        );
        assert_eq!(
            restore_error(&snapshot, incubator_simulation(), Budget::new(1, 0, 10)),
            CheckpointError::BudgetExceeded {
                resource: "evaluations",
                limit: 0,
                actual: 1,
            }
        );

        // rules 为空时运行时不做主体/求值预算检查，capture/restore 保持一致。
        let budget = Budget::new(0, 0, 0);
        let (mut app, stable) = host(empty_rules_simulation(), budget);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.tick, 1);
        assert!(snapshot.rule_timers.is_empty());
        assert_eq!(snapshot.entities.len(), 1);
        assert_eq!(snapshot.entities[0].id, stable);
        let (restored, _dynamic) = restore(&snapshot, empty_rules_simulation(), budget).unwrap();
        assert_eq!(state(restored.world()).unwrap().tick(), 1);
    }

    #[test]
    fn checkpoint_budget_uses_frozen_markers_and_host_restore_must_rebuild_marker() {
        let budget = Budget::new(2, 1, 10);
        let (mut app, _dynamic, (excluded, live)) = host_with_exclusion_marker(budget);
        step(&mut app);
        let runtime = state(app.world()).unwrap();
        assert_eq!(runtime.tick(), 1);
        assert!(runtime.fault().is_none());
        assert_eq!(runtime.due(excluded.0, "lab:heat"), None);
        assert_eq!(runtime.due(live.0, "lab:heat"), Some(6));

        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.entities.len(), 2, "subjects 保留全量实体");
        assert_eq!(
            snapshot.rule_timers,
            vec![RuleTimer {
                entity: live,
                rule: "lab:heat".into(),
                remaining_ticks: 5,
            }]
        );

        // 普通无宿主路径保持严格逻辑计数：2 个匹配主体超过 max_evaluations=1。
        let candidate = fresh_candidate(incubator_simulation(), budget);
        assert_eq!(
            match restore_candidate(&snapshot, candidate) {
                Err(error) => error,
                Ok(_) => panic!("严格路径必须按未排除主体计入求值预算"),
            },
            CheckpointError::BudgetExceeded {
                resource: "evaluations",
                limit: 1,
                actual: 2,
            }
        );

        // 受信回调路径若没有恢复真实 marker，最终预算校验仍失败。
        let candidate = fresh_candidate_with_exclusion_marker(incubator_simulation(), budget);
        assert_eq!(
            match restore_candidate_ordered_with_host(&snapshot, candidate, &[], |_| Ok(())) {
                Err(error) => error,
                Ok(_) => panic!("缺少真实 marker 必须按未排除主体计入预算并失败"),
            },
            CheckpointError::BudgetExceeded {
                resource: "evaluations",
                limit: 1,
                actual: 2,
            }
        );

        // 回调在候选实体恢复后恢复真实 marker，最终校验通过并正常续跑。
        let candidate = fresh_candidate_with_exclusion_marker(incubator_simulation(), budget);
        let (mut restored, _dynamic) =
            restore_candidate_ordered_with_host(&snapshot, candidate, &[], |world| {
                let entity = subject_entity(world, excluded);
                world.entity_mut(entity).insert(ExcludedMarker);
                Ok(())
            })
            .unwrap();
        let restored_state = state(restored.world()).unwrap();
        assert_eq!(restored_state.tick(), 1);
        assert_eq!(restored_state.due(excluded.0, "lab:heat"), None);
        assert_eq!(restored_state.due(live.0, "lab:heat"), Some(6));
        step(&mut restored);
        let restored_state = state(restored.world()).unwrap();
        assert_eq!(restored_state.tick(), 2);
        assert!(restored_state.fault().is_none());

        // 主体预算仍按全量实体计数，排除标记不得缩减 subjects 口径。
        let tight_subjects = Budget::new(1, 1, 10);
        let candidate =
            fresh_candidate_with_exclusion_marker(incubator_simulation(), tight_subjects);
        assert_eq!(
            match restore_candidate_ordered_with_host(&snapshot, candidate, &[], |world| {
                let entity = subject_entity(world, excluded);
                world.entity_mut(entity).insert(ExcludedMarker);
                Ok(())
            },)
            {
                Err(error) => error,
                Ok(_) => panic!("subjects 预算必须保留全量主体计数"),
            },
            CheckpointError::BudgetExceeded {
                resource: "subjects",
                limit: 1,
                actual: 2,
            }
        );
    }

    #[test]
    fn checkpoint_zero_evaluation_budget_allows_all_marked_subjects_roundtrip() {
        let budget = Budget::new(2, 0, 10);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        DynamicWorld::register_query_exclusion_marker::<ExcludedMarker>(app.world_mut());
        let dynamic = install(&mut app, incubator_simulation(), budget).unwrap();
        app.finish();
        app.cleanup();
        let (first, first_id) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        let (second, second_id) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        app.world_mut().entity_mut(first).insert(ExcludedMarker);
        app.world_mut().entity_mut(second).insert(ExcludedMarker);
        step(&mut app);
        let runtime = state(app.world()).unwrap();
        assert_eq!(runtime.tick(), 1);
        assert!(runtime.fault().is_none());
        assert_eq!(runtime.due(first_id.0, "lab:heat"), None);
        assert_eq!(runtime.due(second_id.0, "lab:heat"), None);

        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.entities.len(), 2);
        let candidate = fresh_candidate_with_exclusion_marker(incubator_simulation(), budget);
        let (restored, _dynamic) =
            restore_candidate_ordered_with_host(&snapshot, candidate, &[], |world| {
                for id in [first_id, second_id] {
                    let entity = subject_entity(world, id);
                    world.entity_mut(entity).insert(ExcludedMarker);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(state(restored.world()).unwrap().tick(), 1);
    }

    #[test]
    fn checkpoint_restores_not_due_and_freezes_on_actual_commands_budget() {
        let budget = Budget::new(1, 1, 0);
        let (mut app, stable) = host(incubator_simulation(), budget);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.tick, 1);
        assert_eq!(
            snapshot.rule_timers,
            vec![RuleTimer {
                entity: stable,
                rule: "lab:heat".into(),
                remaining_ticks: 5,
            }]
        );

        // max_commands = 0 不阻止未到期状态恢复；直到实际产生命令时才冻结。
        let (mut restored, _dynamic) = restore(&snapshot, incubator_simulation(), budget).unwrap();
        assert_eq!(state(restored.world()).unwrap().tick(), 1);
        assert_eq!(
            state(restored.world()).unwrap().due(stable.0, "lab:heat"),
            Some(6)
        );
        for _ in 0..4 {
            step(&mut restored);
        }
        assert_eq!(state(restored.world()).unwrap().tick(), 5);
        assert!(state(restored.world()).unwrap().fault().is_none());

        step(&mut restored);
        let current = state(restored.world()).unwrap();
        assert_eq!(current.tick(), 5);
        assert_eq!(current.due(stable.0, "lab:heat"), Some(6));
        assert_eq!(
            current.fault(),
            Some(&RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Evaluate,
                resource: "commands",
                limit: 0,
                actual: 1,
            })
        );

        step(&mut restored);
        assert_eq!(state(restored.world()).unwrap().tick(), 5);
        assert!(matches!(
            capture(restored.world()),
            Err(CheckpointError::Fault(_))
        ));
    }

    const DUAL_PHASE_RULE: &str = r#"{
      "schema": 2,
      "definitions": [
        {
          "id": "lab:simulate_req",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal"] },
          "when": { "all": [{
            "op": "core:lte",
            "left": { "field": "lab:thermal.current_mc" },
            "right": 20500
          }] },
          "trigger": { "kind": "on_enter" },
          "actions": [{ "op": "lab:settle", "amount": 3 }]
        },
        {
          "id": "lab:reaction_req",
          "phase": "engine:reaction",
          "priority": 0,
          "query": { "all": ["lab:thermal"] },
          "when": { "all": [{
            "op": "core:lte",
            "left": 20400,
            "right": { "field": "lab:thermal.current_mc" }
          }] },
          "trigger": { "kind": "on_enter" },
          "actions": [{ "op": "lab:reacted" }]
        }
      ],
      "overrides": []
    }"#;

    fn dual_phase_capabilities() -> RuleCapabilities {
        let mut capabilities = RuleCapabilities::with_core_ops();
        capabilities.enable_reaction();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:settle",
                1,
                "lab:simulate_req",
                [RulePhase::EngineSimulate],
                HostRequestShape::PositiveI32Amount,
            ))
            .unwrap();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:reacted",
                1,
                "lab:reaction_req",
                [RulePhase::EngineReaction],
                HostRequestShape::NoArgs,
            ))
            .unwrap();
        capabilities
    }

    fn host_settle(dynamic: DynamicWorld) -> impl Fn(&mut World) + Send + Sync + 'static {
        move |world: &mut World| {
            let requests: Vec<HostRequestRecord> =
                world.resource::<HostRequestOutput>().simulate().to_vec();
            for request in requests {
                if request.op != "lab:settle" {
                    continue;
                }
                let stable = StableEntityId(request.stable_id);
                let Some(entity) = world.iter_entities().find_map(|entity_ref| {
                    (entity_ref.get::<StableEntityId>() == Some(&stable)).then_some(entity_ref.id())
                }) else {
                    continue;
                };
                dynamic
                    .write_field(
                        world,
                        entity,
                        THERMAL,
                        FieldId::new(1),
                        FieldValue::I32(20400),
                    )
                    .unwrap();
            }
        }
    }

    fn staged_host(
        simulation: CompiledSimulation,
        budget: Budget,
    ) -> (App, DynamicWorld, StableEntityId) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, simulation, budget).unwrap();
        app.add_systems(
            FixedUpdate,
            host_settle(dynamic.clone()).in_set(EngineSet::Combat),
        );
        app.finish();
        app.cleanup();
        let (_entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        (app, dynamic, stable)
    }

    fn dual_phase_host(budget: Budget) -> (App, DynamicWorld, StableEntityId) {
        let simulation = compile_lab_rule_with(DUAL_PHASE_RULE, &dual_phase_capabilities());
        staged_host(simulation, budget)
    }

    #[test]
    fn host_request_dual_phase_observes_combat_settlement_and_clears_on_pause() {
        let (mut app, _dynamic, stable) = dual_phase_host(Budget::default());
        step(&mut app);

        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.tick, 1);
        assert_eq!(
            snapshot_i32(&snapshot, THERMAL, FieldId::new(1)),
            Some(20400)
        );
        let output = app.world().resource::<HostRequestOutput>();
        assert_eq!(
            output.simulate(),
            [HostRequestRecord {
                stable_id: stable.0,
                rule_id: "lab:simulate_req".into(),
                phase: RulePhase::EngineSimulate,
                action_index: 0,
                op: "lab:settle".into(),
                version: 1,
                argument: HostRequestArgument::PositiveI32(3),
                tick: 1,
            }]
        );
        assert_eq!(
            output.reaction(),
            [HostRequestRecord {
                stable_id: stable.0,
                rule_id: "lab:reaction_req".into(),
                phase: RulePhase::EngineReaction,
                action_index: 0,
                op: "lab:reacted".into(),
                version: 1,
                argument: HostRequestArgument::None,
                tick: 1,
            }]
        );
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 1);
        assert!(current.entered(stable.0, "lab:simulate_req"));
        assert!(current.entered(stable.0, "lab:reaction_req"));
        assert!(current.fault().is_none());

        assert!(pause(app.world_mut()));
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 1);
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());
        step(&mut app);
        assert_eq!(state(app.world()).unwrap().tick(), 1);
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());

        assert!(resume(app.world_mut()));
        step(&mut app);
        assert_eq!(state(app.world()).unwrap().tick(), 2);
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());
    }

    #[test]
    fn cumulative_phase_commands_budget_fails_reaction_and_prohibits_save() {
        let budget = Budget {
            max_commands: 1,
            ..Budget::default()
        };
        let (mut app, _dynamic, stable) = dual_phase_host(budget);
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 0);
        assert_eq!(
            current.fault(),
            Some(&RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Evaluate,
                resource: "commands",
                limit: 1,
                actual: 2,
            })
        );
        assert!(current.entered(stable.0, "lab:simulate_req"));
        assert!(!current.entered(stable.0, "lab:reaction_req"));
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());
        assert!(matches!(
            capture(app.world()),
            Err(CheckpointError::Fault(_))
        ));

        step(&mut app);
        assert_eq!(state(app.world()).unwrap().tick(), 0);
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
    }

    #[test]
    fn cumulative_evaluations_budget_and_first_phase_failure_stop_later_phases() {
        let eval_budget = Budget {
            max_evaluations: 1,
            ..Budget::default()
        };
        let (mut app, _dynamic, _stable) = dual_phase_host(eval_budget);
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 0);
        assert_eq!(
            current.fault(),
            Some(&RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Observe,
                resource: "evaluations",
                limit: 1,
                actual: 2,
            })
        );
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());

        let command_budget = Budget {
            max_commands: 0,
            ..Budget::default()
        };
        let (mut app, _dynamic, stable) = dual_phase_host(command_budget);
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 0);
        assert_eq!(
            current.fault(),
            Some(&RuntimeFault::BudgetExceeded {
                stage: RuntimeStage::Evaluate,
                resource: "commands",
                limit: 0,
                actual: 1,
            })
        );
        assert!(!current.entered(stable.0, "lab:simulate_req"));
        assert!(!current.entered(stable.0, "lab:reaction_req"));
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());
    }

    const DUAL_MATCH_RULE: &str = r#"{
      "schema": 2,
      "definitions": [
        {
          "id": "lab:sim_match",
          "phase": "engine:simulate",
          "priority": 0,
          "query": { "all": ["lab:thermal", "lab:heater"] },
          "when": { "all": [
            { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true }
          ] },
          "trigger": { "kind": "on_enter" },
          "actions": [{ "op": "lab:settle", "amount": 1 }]
        },
        {
          "id": "lab:react_match",
          "phase": "engine:reaction",
          "priority": 0,
          "query": { "all": ["lab:thermal"] },
          "when": { "all": [
            { "op": "core:lte", "left": { "field": "lab:thermal.current_mc" }, "right": 20500 }
          ] },
          "trigger": { "kind": "on_enter" },
          "actions": [{ "op": "lab:reacted" }]
        }
      ],
      "overrides": []
    }"#;

    fn dual_match_capabilities() -> RuleCapabilities {
        let mut capabilities = RuleCapabilities::with_core_ops();
        capabilities.enable_reaction();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:settle",
                1,
                "lab:sim_match",
                [RulePhase::EngineSimulate],
                HostRequestShape::PositiveI32Amount,
            ))
            .unwrap();
        capabilities
            .register_host_request(HostRequestCapability::new(
                "lab:reacted",
                1,
                "lab:react_match",
                [RulePhase::EngineReaction],
                HostRequestShape::NoArgs,
            ))
            .unwrap();
        capabilities
    }

    #[test]
    fn rule_match_removal_and_readd_cancel_only_own_phase_state() {
        let simulation = compile_lab_rule_with(DUAL_MATCH_RULE, &dual_match_capabilities());
        let (mut app, dynamic, stable) = host_with_dynamic(simulation, Budget::default());
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert!(current.entered(stable.0, "lab:sim_match"));
        assert!(current.entered(stable.0, "lab:react_match"));
        let entity = subject_entity(app.world(), stable);

        assert!(dynamic
            .remove_component(app.world_mut(), entity, HEATER)
            .unwrap());
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 2);
        assert!(!current.entered(stable.0, "lab:sim_match"));
        assert!(
            current.entered(stable.0, "lab:react_match"),
            "simulate 阶段不得清除 reaction 阶段仍需要的激活状态"
        );

        assert!(dynamic
            .add_component(app.world_mut(), entity, HEATER)
            .unwrap());
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 3);
        assert!(current.entered(stable.0, "lab:sim_match"));
        assert!(current.entered(stable.0, "lab:react_match"));
    }

    fn pause_in_combat(world: &mut World) {
        let _ = pause(world);
    }

    #[test]
    fn pause_in_combat_finishes_step_and_freezes_at_boundary() {
        let simulation = compile_lab_rule_with(DUAL_PHASE_RULE, &dual_phase_capabilities());
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, simulation, Budget::default()).unwrap();
        app.add_systems(
            FixedUpdate,
            (host_settle(dynamic.clone()), pause_in_combat)
                .chain()
                .in_set(EngineSet::Combat),
        );
        app.finish();
        app.cleanup();
        let (_entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();

        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 1);
        assert!(current.paused());
        assert!(current.fault().is_none());
        assert_eq!(
            app.world().resource::<HostRequestOutput>().simulate().len(),
            1
        );
        assert_eq!(
            app.world().resource::<HostRequestOutput>().reaction().len(),
            1
        );
        assert_eq!(capture(app.world()).unwrap().tick, 1);

        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 1);
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .simulate()
            .is_empty());
        assert!(app
            .world()
            .resource::<HostRequestOutput>()
            .reaction()
            .is_empty());

        assert!(resume(app.world_mut()));
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 2);
        assert!(current.entered(stable.0, "lab:simulate_req"));
        assert!(current.entered(stable.0, "lab:reaction_req"));
    }

    #[test]
    fn nonmatching_entities_keep_observe_and_checkpoint_budgets_consistent() {
        let budget = Budget::new(2, 1, 10);
        let (mut app, dynamic, stable) = host_with_dynamic(incubator_simulation(), budget);
        let (second, _second_stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        assert!(dynamic
            .remove_component(app.world_mut(), second, HEATER)
            .unwrap());
        step(&mut app);
        let current = state(app.world()).unwrap();
        assert_eq!(current.tick(), 1);
        assert!(current.fault().is_none());
        assert_eq!(current.due(stable.0, "lab:heat"), Some(6));
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(snapshot.entities.len(), 2);
        let (restored, _dynamic) = restore(&snapshot, incubator_simulation(), budget).unwrap();
        assert_eq!(state(restored.world()).unwrap().tick(), 1);
    }

    #[test]
    fn forget_subject_clears_state_after_entity_despawn_allows_capture() {
        let (mut app, stable) = host(on_enter_simulation(), Budget::default());
        step(&mut app);
        let entity = subject_entity(app.world(), stable);
        assert!(state(app.world()).unwrap().entered(stable.0, "lab:heat"));
        app.world_mut().despawn(entity);
        assert!(matches!(
            capture(app.world()),
            Err(CheckpointError::InvalidState(_))
        ));
        app.world_mut()
            .resource_mut::<SimulationState>()
            .forget_subject(stable.0);
        let snapshot = capture(app.world()).unwrap();
        assert!(snapshot.entities.is_empty());
        assert!(snapshot.entered.is_empty());
    }

    #[test]
    fn active_storage_is_rule_major_sorted_and_preserves_due_order() {
        let mut direct = SimulationState::default();
        direct.set_active(2, "lab:b", Some(Active::Due(7)));
        direct.set_active(1, "lab:b", Some(Active::Due(5)));
        direct.set_active(2, "lab:a", Some(Active::Due(9)));
        direct.set_active(1, "lab:a", Some(Active::Entered));
        assert_eq!(
            direct.active_slice("lab:a"),
            &[(1, Active::Entered), (2, Active::Due(9))]
        );
        assert_eq!(
            direct.dues().collect::<Vec<_>>(),
            vec![(1, "lab:b", 5), (2, "lab:a", 9), (2, "lab:b", 7)]
        );
        direct.forget_subject(1);
        assert_eq!(direct.active_slice("lab:a"), &[(2, Active::Due(9))]);
        assert_eq!(direct.active_slice("lab:b"), &[(2, Active::Due(7))]);
    }

    #[test]
    fn uniform_timers_restore_and_resume_across_deadline() {
        let (mut original, dynamic, first) =
            host_with_dynamic(incubator_simulation(), Budget::default());
        for _ in 1..64 {
            dynamic
                .spawn_from_prototype(original.world_mut(), "lab:incubator")
                .unwrap();
        }
        step(&mut original);
        assert_eq!(crate::simulation::column_commits(original.world()), 1);
        let saved = capture(original.world()).unwrap();
        assert_eq!(saved.rule_timers.len(), 64);
        let (mut restored, _) = restore(&saved, incubator_simulation(), Budget::default()).unwrap();
        let mut a = state(original.world()).unwrap().clone();
        let mut b = state(restored.world()).unwrap().clone();
        assert_eq!(a.active, b.active);
        a.forget_subject(first.0);
        b.forget_subject(first.0);
        assert_eq!(a.active, b.active);
        assert_eq!(a.dues().count(), 63);
        for _ in 0..11 {
            step(&mut original);
            step(&mut restored);
            assert_eq!(
                capture(original.world()).unwrap(),
                capture(restored.world()).unwrap()
            );
        }
    }

    #[test]
    fn commit_replaces_rule_slice_linearly_and_checkpoint_keeps_subject_order() {
        let (mut app, dynamic, first) =
            host_with_dynamic(incubator_simulation(), Budget::default());
        let (_second_entity, second) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        let (_third_entity, third) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        step(&mut app);
        {
            let current = state(app.world()).unwrap();
            assert_eq!(
                current.active_slice("lab:heat"),
                &[
                    (first.0, Active::Due(6)),
                    (second.0, Active::Due(6)),
                    (third.0, Active::Due(6)),
                ]
            );
            assert_eq!(
                current.dues().collect::<Vec<_>>(),
                vec![
                    (first.0, "lab:heat", 6),
                    (second.0, "lab:heat", 6),
                    (third.0, "lab:heat", 6),
                ]
            );
        }

        let second_entity = subject_entity(app.world(), second);
        assert!(dynamic
            .remove_component(app.world_mut(), second_entity, HEATER)
            .unwrap());
        step(&mut app);
        {
            let current = state(app.world()).unwrap();
            assert_eq!(
                current.active_slice("lab:heat"),
                &[(first.0, Active::Due(6)), (third.0, Active::Due(6))]
            );
        }
        let snapshot = capture(app.world()).unwrap();
        assert_eq!(
            snapshot
                .rule_timers
                .iter()
                .map(|timer| (timer.entity.0, timer.rule.as_str(), timer.remaining_ticks))
                .collect::<Vec<_>>(),
            vec![(first.0, "lab:heat", 4), (third.0, "lab:heat", 4)]
        );
        let (restored, _dynamic) =
            restore(&snapshot, incubator_simulation(), Budget::default()).unwrap();
        assert_eq!(
            state(restored.world()).unwrap().active_slice("lab:heat"),
            &[(first.0, Active::Due(6)), (third.0, Active::Due(6))]
        );
    }

    #[derive(bevy::prelude::Component)]
    struct ExcludedMarker;

    fn fresh_candidate(simulation: CompiledSimulation, budget: Budget) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let _ = install(&mut app, simulation, budget).unwrap();
        app.finish();
        app.cleanup();
        app
    }

    fn fresh_candidate_with_exclusion_marker(
        simulation: CompiledSimulation,
        budget: Budget,
    ) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        DynamicWorld::register_query_exclusion_marker::<ExcludedMarker>(app.world_mut());
        let _ = install(&mut app, simulation, budget).unwrap();
        app.finish();
        app.cleanup();
        app
    }

    fn host_with_exclusion_marker(
        budget: Budget,
    ) -> (App, DynamicWorld, (StableEntityId, StableEntityId)) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        DynamicWorld::register_query_exclusion_marker::<ExcludedMarker>(app.world_mut());
        let dynamic = install(&mut app, incubator_simulation(), budget).unwrap();
        app.finish();
        app.cleanup();
        let (excluded_entity, excluded) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        app.world_mut()
            .entity_mut(excluded_entity)
            .insert(ExcludedMarker);
        let (_live_entity, live) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .unwrap();
        (app, dynamic, (excluded, live))
    }

    fn host_with_subjects(count: usize) -> (App, Vec<StableEntityId>) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, incubator_simulation(), Budget::default()).unwrap();
        app.finish();
        app.cleanup();
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            let (_entity, stable) = dynamic
                .spawn_from_prototype(app.world_mut(), "lab:incubator")
                .unwrap();
            ids.push(stable);
        }
        (app, ids)
    }

    fn assert_subject_local_order(world: &World, expected: &[StableEntityId]) {
        let entities: Vec<Entity> = expected
            .iter()
            .map(|&id| subject_entity(world, id))
            .collect();
        assert!(
            entities.windows(2).all(|pair| pair[0] < pair[1]),
            "本地 Entity 次序应为 {expected:?}，实际 {entities:?}"
        );
    }

    #[test]
    fn restore_candidate_ordered_controls_reverse_and_partial_subject_order() {
        let (mut app, ids) = host_with_subjects(3);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        let before = snapshot.clone();
        assert_eq!(
            snapshot
                .entities
                .iter()
                .map(|entity| entity.id)
                .collect::<Vec<_>>(),
            ids
        );
        assert!(snapshot
            .entities
            .windows(2)
            .all(|pair| pair[0].id.0 < pair[1].id.0));

        let reverse = [ids[2], ids[1], ids[0]];
        let candidate = fresh_candidate(incubator_simulation(), Budget::default());
        let (restored, _dynamic) =
            restore_candidate_ordered(&snapshot, candidate, &reverse).unwrap();
        assert_subject_local_order(restored.world(), &reverse);
        assert_eq!(state(restored.world()).unwrap().tick(), 1);
        for id in &ids {
            assert_eq!(
                state(restored.world()).unwrap().due(id.0, "lab:heat"),
                Some(6)
            );
        }
        assert_eq!(
            capture(restored.world()).unwrap().entities,
            snapshot.entities
        );
        assert_eq!(snapshot, before, "恢复不得改写快照或规范实体排序");

        let partial = [ids[1]];
        let candidate = fresh_candidate(incubator_simulation(), Budget::default());
        let (restored, _dynamic) =
            restore_candidate_ordered(&snapshot, candidate, &partial).unwrap();
        assert_subject_local_order(restored.world(), &[ids[1], ids[0], ids[2]]);
        assert_eq!(snapshot, before);
        assert!(snapshot
            .entities
            .windows(2)
            .all(|pair| pair[0].id.0 < pair[1].id.0));
    }

    #[test]
    fn restore_candidate_ordered_rejects_bad_ordered_references() {
        let (mut app, ids) = host_with_subjects(2);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        let before = snapshot.clone();
        for bad in [
            vec![StableEntityId(0)],
            vec![ids[0], ids[0]],
            vec![StableEntityId(99)],
        ] {
            let candidate = fresh_candidate(incubator_simulation(), Budget::default());
            let error = match restore_candidate_ordered(&snapshot, candidate, &bad) {
                Ok(_) => panic!("坏有序引用应被预检拒绝：{bad:?}"),
                Err(error) => error,
            };
            assert!(
                matches!(error, CheckpointError::InvalidState(_)),
                "坏有序引用应被预检拒绝：{error:?}"
            );
            assert_eq!(snapshot, before);
        }
    }

    #[test]
    fn restore_candidate_ordered_reuses_entity_slots_in_subject_order() {
        let (mut app, ids) = host_with_subjects(3);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        let before = snapshot.clone();
        let desired = [ids[2], ids[0], ids[1]];

        let mut candidate = fresh_candidate(incubator_simulation(), Budget::default());
        let mut temporary: Vec<Entity> = Vec::new();
        // 跨过 Bevy 0.19 的 128 槽本地释放缓存。
        for _ in 0..256 {
            temporary.push(candidate.world_mut().spawn_empty().id());
        }
        let mut freed_indices: Vec<u32> =
            temporary.iter().map(|entity| entity.index_u32()).collect();
        freed_indices.sort_unstable();
        temporary.sort();
        for entity in temporary {
            candidate.world_mut().despawn(entity);
        }

        let (restored, _dynamic) =
            restore_candidate_ordered(&snapshot, candidate, &[ids[2], ids[0]]).unwrap();
        assert_subject_local_order(restored.world(), &desired);
        let restored_indices: Vec<u32> = desired
            .iter()
            .map(|&id| subject_entity(restored.world(), id).index_u32())
            .collect();
        assert!(
            restored_indices
                .iter()
                .all(|index| freed_indices.binary_search(index).is_ok()),
            "应复用候选中的空闲实体槽位"
        );
        assert_eq!(
            capture(restored.world()).unwrap().entities,
            snapshot.entities
        );
        assert_eq!(snapshot, before);
        assert!(snapshot
            .entities
            .windows(2)
            .all(|pair| pair[0].id.0 < pair[1].id.0));
    }

    #[test]
    fn restore_candidate_reuses_runtime_validation_and_rejects_modules() {
        let (mut app, stable) = host(incubator_simulation(), Budget::default());
        step(&mut app);
        step(&mut app);
        let snapshot = capture(app.world()).unwrap();
        let candidate = fresh_candidate(incubator_simulation(), Budget::default());
        let (mut restored, _restored_dynamic) = restore_candidate(&snapshot, candidate).unwrap();
        assert_eq!(state(restored.world()).unwrap().tick(), 2);
        assert_eq!(
            state(restored.world()).unwrap().due(stable.0, "lab:heat"),
            Some(6)
        );
        step(&mut restored);
        assert_eq!(state(restored.world()).unwrap().tick(), 3);

        let mut with_module = snapshot.clone();
        with_module.modules.push(ModuleSnapshot {
            id: "host:mod".into(),
            version: 1,
            payload: vec![1],
        });
        with_module.validate().unwrap();
        assert!(matches!(
            restore_error(&with_module, incubator_simulation(), Budget::default()),
            CheckpointError::InvalidState(_)
        ));
        let candidate = fresh_candidate(incubator_simulation(), Budget::default());
        assert!(matches!(
            restore_candidate(&with_module, candidate),
            Err(CheckpointError::InvalidState(_))
        ));

        let mut stepped = fresh_candidate(incubator_simulation(), Budget::default());
        step(&mut stepped);
        assert!(matches!(
            restore_candidate(&snapshot, stepped),
            Err(CheckpointError::InvalidState(_))
        ));

        let mut faulty_app = App::new();
        faulty_app.add_plugins(MinimalPlugins);
        let faulty_dynamic = install(
            &mut faulty_app,
            incubator_simulation(),
            Budget::new(0, 10, 10),
        )
        .unwrap();
        faulty_app.finish();
        faulty_app.cleanup();
        let _ = faulty_dynamic
            .spawn_from_prototype(faulty_app.world_mut(), "lab:incubator")
            .unwrap();
        step(&mut faulty_app);
        assert!(matches!(
            restore_candidate(&snapshot, faulty_app),
            Err(CheckpointError::Fault(_))
        ));
    }
}

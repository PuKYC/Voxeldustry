//! 安装期系统工厂：一次绑定每条规则的查询、算子、暂存区和发布槽。
//! Observe 只按规则序预留主体预算；Evaluate 中各系统并行读 ECS，Commit 统一写回。

use super::*;
use crate::dynamic::{DirectReadParam, RuleReadQuery};
use crate::simulation::eval::precompiled::{BoundOperator, BoundRule};
use bevy::ecs::{
    schedule::{
        graph::{DiGraph, Direction},
        FlattenedDependencies, NodeId, ScheduleBuildError, ScheduleBuildPass, ScheduleConfigs,
        ScheduleGraph, SystemKey, SystemSetKey,
    },
    system::{ParamBuilder, ScheduleSystem, SystemParamBuilder},
};

#[derive(SystemSet, Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub(super) struct Internal;

#[derive(Resource)]
struct Isolated(bool);

/// 只在整个固定步都是无条件的内置独占系统时允许合并。增删系统或条件时重新判定。
#[derive(Debug)]
pub(super) struct CheckIsolation;

impl ScheduleBuildPass for CheckIsolation {
    type EdgeOptions = ();
    fn add_dependency(&mut self, _: NodeId, _: NodeId, _: Option<&()>) {}
    fn collapse_set(
        &mut self,
        _: SystemSetKey,
        _: &indexmap::IndexSet<SystemKey, bevy::platform::hash::FixedHasher>,
        _: &DiGraph<NodeId>,
    ) -> impl Iterator<Item = (NodeId, NodeId)> {
        std::iter::empty()
    }
    fn build(
        &mut self,
        world: &mut World,
        graph: &mut ScheduleGraph,
        _: FlattenedDependencies<'_>,
    ) -> Result<(), ScheduleBuildError> {
        let closed = graph
            .system_sets
            .get_key(Internal.intern())
            .is_some_and(|internal| {
                graph
                    .system_sets
                    .iter()
                    .all(|(_, _, conditions)| conditions.is_empty())
                    && graph.systems.iter().all(|(key, system, conditions)| {
                        conditions.is_empty()
                            && system.is_exclusive()
                            && graph
                                .hierarchy()
                                .graph()
                                .edges_directed(NodeId::System(key), Direction::Incoming)
                                .any(|(parent, _)| parent == NodeId::Set(internal))
                    })
            });
        world.insert_resource(Isolated(closed));
        Ok(())
    }
}

#[cfg(test)]
#[derive(Resource)]
pub(crate) struct ReferenceWorld;

#[cfg(test)]
struct Oracle(RulePlan, Vec<(StableTypeId, FieldId)>);

#[cfg(test)]
impl BoundOperator for Oracle {
    fn apply(
        &mut self,
        tick: u64,
        active: Option<Active>,
        values: &[DynamicValue],
        result: &mut ActionResult,
    ) -> Result<Option<Active>, EvalError> {
        super::super::eval::evaluate_into(
            &self.0,
            tick,
            active,
            |address| {
                let slot = self
                    .1
                    .binary_search(&(address.component_id, address.field_id))
                    .ok()?;
                field_value(values[slot])
            },
            result,
        )
    }
}

/// 工厂只在安装时访问整张规则表，生成的系统各自持有单条规则的算子。
pub(super) fn make_systems(
    world: &mut World,
    specs: Vec<(usize, String, RulePhase, RuleReadQuery)>,
) -> Vec<ScheduleConfigs<ScheduleSystem>> {
    let runtime = world.resource::<RuntimeData>();
    let rules = Arc::clone(&runtime.rules);
    let budget = runtime.budget;
    let simulate_count = runtime.simulate_rules.len();
    let reaction_count = runtime.reaction_rules.len();
    let mut systems = Vec::with_capacity(specs.len() * 2);
    for (index, id, phase, query) in specs {
        let (observe, evaluate) = match phase {
            RulePhase::EngineSimulate => {
                (RuntimeSet::SimulateObserve, RuntimeSet::SimulateEvaluate)
            }
            RulePhase::EngineReaction => {
                (RuntimeSet::ReactionObserve, RuntimeSet::ReactionEvaluate)
            }
        };
        let name = format!("observe::{id}");
        let sole_rule = match phase {
            RulePhase::EngineSimulate => simulate_count == 1,
            RulePhase::EngineReaction => reaction_count == 1,
        };
        let rule = &rules[index];
        let compiled = rule.precompiled.as_ref().expect("eligible phase");
        let slots = compiled
            .bind_slots(&query.read_fields().collect::<Vec<_>>())
            .expect("all compiled operands belong to the rule query");
        let spec = SystemSpec {
            immediate: false,
            inputs: Vec::new(),
            scratch: None,
            sole_rule,
            index,
            id: id.clone(),
            budget,
        };
        // 仅这里按后端分派；返回值在生成完整 System 之后才做类型擦除。
        #[cfg(test)]
        let reference = world.contains_resource::<ReferenceWorld>();
        #[cfg(not(test))]
        let reference = false;
        let system = if reference {
            #[cfg(test)]
            {
                make_system(
                    world,
                    phase,
                    &query,
                    spec,
                    Oracle(rule.plan.clone(), query.read_fields().collect()),
                )
            }
            #[cfg(not(test))]
            unreachable!()
        } else {
            match compiled.bind_operator(rule.kernel.as_ref(), slots) {
                BoundRule::Interval(op) => make_system(world, phase, &query, spec, op),
                BoundRule::OnEnter(op) => make_system(world, phase, &query, spec, op),
                BoundRule::External(op) => make_system(world, phase, &query, spec, op),
            }
        };
        systems.push(system.in_set(evaluate).in_set(Internal));
        if sole_rule {
            let mut ids = world.query::<&StableEntityId>();
            let mut reader = (query.param_builder(),).build_state(world);
            let observer = move |world: &mut World| {
                match phase {
                    RulePhase::EngineSimulate => simulate_observe(world),
                    RulePhase::EngineReaction => reaction_observe(world),
                }
                let frame = world.resource::<ObserveFrame>();
                if !frame.is_active() {
                    return;
                }
                validate_identity_census(&ids.query(world), frame, world.resource::<RuntimeData>());
                let (param,) = reader.get(world).expect("installed read query");
                observe_rule(
                    index,
                    &id,
                    budget.max_evaluations,
                    &param,
                    frame,
                    !world.resource::<RuleTrace>().is_enabled(),
                );
                finish_observe(world, phase);
            };
            systems.push(
                observer
                    .in_set(observe)
                    .in_set(RuleObserveSet(index))
                    .in_set(Internal),
            );
            continue;
        }
        let observer = (
            query.param_builder(),
            ParamBuilder::resource::<ObserveFrame>(),
            ParamBuilder::resource::<RuleTrace>(),
        )
            .build_state(world)
            .build_system(
                move |param: RuleReadParam<'_, '_>,
                      frame: Res<ObserveFrame>,
                      trace: Res<RuleTrace>| {
                    observe_rule(
                        index,
                        &id,
                        budget.max_evaluations,
                        &param,
                        &frame,
                        !trace.is_enabled(),
                    );
                },
            )
            .with_name(name);
        systems.push(observer.in_set(observe).in_set(RuleObserveSet(index)));
    }
    systems
}

fn make_system<O: BoundOperator>(
    world: &mut World,
    phase: RulePhase,
    query: &RuleReadQuery,
    mut spec: SystemSpec,
    mut operator: O,
) -> ScheduleSystem {
    let index = spec.index;
    let name = format!("rule::{}", spec.id);
    if spec.sole_rule {
        let mut reader = (query.direct_param_builder(),).build_state(world);
        let system = move |world: &mut World| {
            let state = world.resource::<SimulationState>();
            if !state.phase_ready(phase) {
                return;
            }
            let (param,) = reader.get(world).expect("installed column query");
            spec.immediate = world.get_resource::<Isolated>().is_some_and(|s| s.0);
            let result = world
                .resource::<SharedObservation>()
                .get(phase)
                .ok_or(RuntimeFault::MissingObservation)
                .and_then(|snapshot| {
                    let observed = &snapshot.rules[index];
                    let source = match observed.direct_count {
                        Some(count) => Source::Query(&param, count),
                        None => Source::Batch(&observed.batch),
                    };
                    spec.run(&mut operator, source, snapshot.tick, state)
                });
            let immediate = result
                .as_ref()
                .is_ok_and(|p| p.column.as_ref().is_some_and(|c| c.current.is_some()));
            world.resource::<Frame>().slots[index].publish(result);
            if immediate {
                commit_phase(world, phase);
            }
        };
        return Box::new(IntoSystem::into_system(system).with_name(name));
    }
    Box::new(
        (
            query.direct_param_builder(),
            ParamBuilder::resource::<SharedObservation>(),
            ParamBuilder::resource::<SimulationState>(),
            ParamBuilder::resource::<Frame>(),
        )
            .build_state(world)
            .build_system(
                move |param: DirectReadParam<'_, '_>,
                      observations: Res<SharedObservation>,
                      state: Res<SimulationState>,
                      frame: Res<Frame>| {
                    if !state.phase_ready(phase) {
                        return;
                    }
                    let result = observations
                        .get(phase)
                        .ok_or(RuntimeFault::MissingObservation)
                        .and_then(|snapshot| {
                            let observed = &snapshot.rules[index];
                            match observed.direct_count {
                                Some(count) => spec.run(
                                    &mut operator,
                                    Source::Query(&param, count),
                                    snapshot.tick,
                                    &state,
                                ),
                                None => spec.run(
                                    &mut operator,
                                    Source::Batch(&observed.batch),
                                    snapshot.tick,
                                    &state,
                                ),
                            }
                        });
                    frame.slots[index].publish(result);
                },
            )
            .with_name(name),
    )
}

enum Source<'a, 'w, 's> {
    Query(&'a DirectReadParam<'w, 's>, usize),
    Batch(&'a RuleReadBatch),
}

struct SystemSpec {
    immediate: bool,
    inputs: Vec<Vec<u8>>,
    scratch: Option<Arc<ColumnPublication>>,
    sole_rule: bool,
    index: usize,
    id: String,
    budget: Budget,
}

impl SystemSpec {
    fn column(
        &mut self,
        operator: &impl BoundOperator,
        query: &DirectReadParam<'_, '_>,
        count: usize,
        tick: u64,
        state: &SimulationState,
    ) -> Option<RulePublication> {
        let (ticks, ty, field) = operator.interval_column()?;
        let active = state.active.get(&self.id);
        let old = active
            .and_then(|entries| entries.iter().next())
            .map(|entry| entry.1);
        let (next, fire) =
            crate::rules::advance(old, true, crate::rules::Trigger::Interval { ticks }, tick)
                .ok()?;
        let next = next?;
        // 不按主体拆分到期批次。混合到期、增删匹配或算术错误交回逐主体路径精确处理。
        query.single_table(count, |entities, ids, fields, columns| {
            let buffer = self.scratch.get_or_insert_with(|| {
                Arc::new(ColumnPublication {
                    current: None,
                    matches: 0,
                    writes: 0,
                    entities: Vec::new(),
                    ids: Vec::new(),
                    selected: Vec::new(),
                    outputs: Vec::new(),
                    ty,
                    field,
                    next,
                    old,
                })
            });
            let batch = Arc::get_mut(buffer)?;
            let immediate =
                self.immediate && old.is_some() && matches!(active, Some(Timers::Uniform { .. }));
            let same_ids = !immediate
                && crate::identity::id_words(ids) == crate::identity::id_words(&batch.ids);
            let full = matches!(active, Some(Timers::Uniform { ids, .. }) if ids.len() == count);
            if !full && !same_ids && !crate::identity::strictly_increasing(ids, 0) {
                return None;
            }
            batch.old = old;
            batch.next = next;
            let selected = &mut batch.selected;
            let outputs = &mut batch.outputs;
            // 保留已初始化的尾部，只发布本次命中的前缀，稀疏命中时无需反复清零整列。
            if selected.len() < count {
                selected.resize(count, 0);
            }
            if fire && outputs.len() < count {
                outputs.resize(count, 0);
            }
            // 缓存只保存上次纯条件结果。逐字节相同才可复用；到期总是重新执行机器码。
            // 即使表发生迁移，行号也只对应这次借出的列，仍需重新核对稳定 ID 与计时状态。
            let hit = !fire
                && !self.inputs.is_empty()
                && self.inputs.len() == columns.len()
                && self
                    .inputs
                    .iter()
                    .zip(columns)
                    .all(|(prior, current)| prior.as_slice() == *current);
            let matches = if hit {
                batch.matches
            } else {
                // 先失效，再允许机器码覆盖 selected；错误路径不得复用部分结果。
                if let Some(first) = self.inputs.first_mut() {
                    first.clear();
                }
                let matched = operator.batch(fields, count, fire, selected, outputs)?;
                if !fire
                    && columns
                        .iter()
                        .try_fold(0usize, |n, col| n.checked_add(col.len()))?
                        <= 8 * 1024 * 1024
                {
                    self.inputs.resize_with(columns.len(), Vec::new);
                    for (dst, src) in self.inputs.iter_mut().zip(columns) {
                        dst.clear();
                        dst.extend_from_slice(src);
                    }
                }
                matched
            };
            batch.matches = matches;
            batch.writes = if fire { matches } else { 0 };
            let selected = &selected[..matches];
            if old.is_some()
                && !match active? {
                    Timers::Uniform { ids: previous, .. } if previous.len() == matches => {
                        if matches == count {
                            // 生成循环按行递增，每行至多输出一次；全命中时无需间接寻址。
                            crate::identity::id_words(ids) == previous
                        } else {
                            previous
                                .iter()
                                .zip(selected.iter())
                                .all(|(&id, &row)| ids[row as usize].0 == id)
                        }
                    }
                    Timers::Individual(items) if items.len() == matches => items
                        .iter()
                        .zip(selected.iter())
                        .all(|(&(id, timer), &row)| {
                            Some(timer) == old && ids[row as usize].0 == id
                        }),
                    _ => false,
                }
            {
                return None;
            }
            if fire && matches > self.budget.max_commands.saturating_sub(state.step_commands) {
                return None;
            }
            batch.current = immediate.then_some((entities[0], count));
            if !immediate
                && crate::dynamic::entity_words(&batch.entities)
                    != crate::dynamic::entity_words(entities)
            {
                batch.entities.clear();
                batch.entities.extend_from_slice(entities);
            }
            if !immediate && !same_ids {
                batch.ids.clear();
                batch.ids.extend_from_slice(ids);
            }
            Some(RulePublication {
                rule_index: self.index,
                tick,
                subjects: Vec::new(),
                actions: ActionResult::default(),
                column: Some(Arc::clone(buffer)),
            })
        })
    }

    fn run(
        &mut self,
        operator: &mut impl BoundOperator,
        source: Source<'_, '_, '_>,
        tick: u64,
        state: &SimulationState,
    ) -> Result<RulePublication, RuntimeFault> {
        let count = match source {
            Source::Query(_, count) => count,
            Source::Batch(batch) => batch.subjects.len(),
        };
        if self.sole_rule && count >= 64 {
            if let Source::Query(query, _) = source {
                if let Some(result) = self.column(operator, query, count, tick, state) {
                    return Ok(result);
                }
            }
        }
        let mut timers = state.timers(&self.id).peekable();
        let mut actions = ActionResult::default();
        let mut subjects = Vec::with_capacity(count);
        let mut error = None;
        let dynamic_error = |e| dynamic_fault(RuntimeStage::Observe, Some(&self.id), None, e);
        let mut visit = |StableEntityId(id), entity, values: &[DynamicValue]| {
            if error.is_some() {
                return;
            }
            while timers.peek().is_some_and(|(key, _)| *key < id) {
                timers.next();
            }
            let active = timers
                .next_if(|(key, _)| *key == id)
                .map(|(_, active)| active);
            let start = actions.writes.len();
            let request_start = actions.requests.len();
            let next_active = match operator.apply(tick, active, values, &mut actions) {
                Ok(next) => next,
                Err(cause) => {
                    error = Some(RuntimeFault::Evaluation {
                        rule: self.id.clone(),
                        stable_id: id,
                        error: cause,
                    });
                    return;
                }
            };
            let actual = state
                .step_commands
                .saturating_add(actions.writes.len())
                .saturating_add(actions.requests.len());
            if actual > self.budget.max_commands {
                error = Some(RuntimeFault::BudgetExceeded {
                    stage: RuntimeStage::Evaluate,
                    resource: "commands",
                    limit: self.budget.max_commands,
                    actual,
                });
                return;
            }
            subjects.push(SubjectOutcome {
                stable_id: id,
                entity,
                next_active,
                writes: start..actions.writes.len(),
                requests: request_start..actions.requests.len(),
            });
        };
        match source {
            Source::Batch(batch) => {
                for &(id, entity, offset) in &batch.subjects {
                    visit(id, entity, &batch.values[offset..offset + batch.keys.len()]);
                }
            }
            Source::Query(query, _) => {
                if !query.visit_ordered(count, visit).map_err(dynamic_error)? {
                    // 不发布部分结果；表迁移后按稳定 ID 重排，仍复用同一预编译规则。
                    let batch = query.read_batch_bounded(count).map_err(dynamic_error)?;
                    if batch.subjects.len() != count {
                        return Err(RuntimeFault::Internal(
                            "query membership changed during phase",
                        ));
                    }
                    drop((subjects, actions));
                    return self.run(operator, Source::Batch(&batch), tick, state);
                }
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        if subjects.len() != count {
            return Err(RuntimeFault::Internal(
                "query membership changed during phase",
            ));
        }
        Ok(RulePublication {
            column: None,
            rule_index: self.index,
            tick,
            subjects,
            actions,
        })
    }
}

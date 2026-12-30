//! 安装期系统工厂：一次绑定每条规则的查询、算子、暂存区和发布槽。
//! Observe 只按规则序预留主体预算；Evaluate 中各系统并行读 ECS，Commit 统一写回。

use super::*;
use crate::dynamic::{DirectReadParam, RuleReadQuery};
use crate::simulation::eval::precompiled::{BoundOperator, BoundRule};
use bevy::ecs::{
    schedule::ScheduleConfigs,
    system::{ParamBuilder, ScheduleSystem, SystemParamBuilder},
};

pub(super) fn eligible(indices: &[usize], rules: &[RuleRuntime], fusion: FusionPolicy) -> bool {
    !indices.is_empty()
        && (!fusion.enabled() || indices.len() == 1)
        && indices
            .iter()
            .all(|&index| rules[index].precompiled.is_some())
}

/// 工厂只在安装时访问整张规则表，生成的系统各自持有单条规则的算子。
pub(super) fn make_systems(
    world: &mut World,
    specs: Vec<(usize, String, RulePhase, RuleReadQuery)>,
) -> Vec<ScheduleConfigs<ScheduleSystem>> {
    let runtime = world.resource::<RuntimeData>();
    let fusion = world
        .get_resource::<FusionPolicy>()
        .copied()
        .unwrap_or_default();
    let simulate = eligible(&runtime.simulate_rules, &runtime.rules, fusion);
    let reaction = eligible(&runtime.reaction_rules, &runtime.rules, fusion);
    let rules = Arc::clone(&runtime.rules);
    let budget = runtime.budget;
    let mut systems = Vec::with_capacity(specs.len() * 2);
    for (index, id, phase, query) in specs {
        let (direct, observe, evaluate) = match phase {
            RulePhase::EngineSimulate => (
                simulate,
                RuntimeSet::SimulateObserve,
                RuntimeSet::SimulateEvaluate,
            ),
            RulePhase::EngineReaction => (
                reaction,
                RuntimeSet::ReactionObserve,
                RuntimeSet::ReactionEvaluate,
            ),
        };
        let name = format!("observe::{id}");
        if direct {
            let rule = &rules[index];
            let compiled = rule.precompiled.as_ref().expect("eligible phase");
            let slots = compiled
                .bind_slots(&query.read_fields().collect::<Vec<_>>())
                .expect("all compiled operands belong to the rule query");
            let spec = SystemSpec {
                index,
                id: id.clone(),
                budget,
            };
            // 仅这里按后端分派；返回值在生成完整 System 之后才做类型擦除。
            let system = match compiled.bind_operator(rule.kernel.as_ref(), slots) {
                BoundRule::Interval(op) => make_system(world, phase, &query, spec, op),
                BoundRule::OnEnter(op) => make_system(world, phase, &query, spec, op),
                BoundRule::External(op) => make_system(world, phase, &query, spec, op),
                #[cfg(any(test, feature = "validation"))]
                BoundRule::Template(op) => make_system(world, phase, &query, spec, op),
            };
            systems.push(system.in_set(evaluate));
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
                        direct && !trace.is_enabled(),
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
    spec: SystemSpec,
    mut operator: O,
) -> ScheduleSystem {
    let index = spec.index;
    let name = format!("rule::{}", spec.id);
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
    index: usize,
    id: String,
    budget: Budget,
}

impl SystemSpec {
    fn run(
        &self,
        operator: &mut impl BoundOperator,
        source: Source<'_, '_, '_>,
        tick: u64,
        state: &SimulationState,
    ) -> Result<RulePublication, RuntimeFault> {
        let count = match source {
            Source::Query(_, count) => count,
            Source::Batch(batch) => batch.subjects.len(),
        };
        let mut timers = state.active_slice(&self.id).iter().copied().peekable();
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
            rule_index: self.index,
            tick,
            subjects,
            actions,
        })
    }
}

//! 安装时把查询和模板封装进同一个只读 Bevy System。
//! Observe 只按规则序预留主体预算；Evaluate 中各系统并行读 ECS，Commit 统一写回。

use super::*;
use crate::dynamic::{DirectReadParam, RuleReadQuery};

pub(super) fn eligible(indices: &[usize], rules: &[RuleRuntime], fusion: FusionPolicy) -> bool {
    !indices.is_empty()
        && (!fusion.enabled() || indices.len() == 1)
        && indices
            .iter()
            .all(|&index| rules[index].precompiled.is_some())
}

pub(super) fn install(
    app: &mut App,
    phase: RulePhase,
    index: usize,
    query: &RuleReadQuery,
) -> bool {
    let runtime = app.world().resource::<RuntimeData>();
    let fusion = app
        .world()
        .get_resource::<FusionPolicy>()
        .copied()
        .unwrap_or_default();
    if !eligible(&runtime.phase_rules(phase), &runtime.rules, fusion) {
        return false;
    }
    let rules = Arc::clone(&runtime.rules);
    let compiled = rules[index].precompiled.as_ref().expect("checked template");
    let slots = compiled
        .bind_slots(&query.read_fields().collect::<Vec<_>>())
        .expect("all compiled operands must belong to the rule query");
    let budget = runtime.budget;
    let system = (
        query.direct_param_builder(),
        ParamBuilder::resource::<SharedObservation>(),
        ParamBuilder::resource::<SimulationState>(),
        ParamBuilder::resource::<Frame>(),
    )
        .build_state(app.world_mut())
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
                        let rule = &rules[index];
                        let observed = &snapshot.rules[index];
                        let Some(count) = observed.direct_count else {
                            // 逐字段追踪要保留阶段输入。
                            return evaluate_batch(
                                index,
                                rule,
                                &observed.batch,
                                snapshot.tick,
                                &state,
                                budget,
                            );
                        };
                        DirectSystem {
                            index,
                            rule,
                            slots: &slots,
                            budget,
                        }
                        .run(&param, count, snapshot.tick, &state)
                    });
                frame.slots[index].publish(result);
            },
        );
    let set = match phase {
        RulePhase::EngineSimulate => RuntimeSet::SimulateEvaluate,
        RulePhase::EngineReaction => RuntimeSet::ReactionEvaluate,
    };
    app.add_systems(FixedUpdate, system.in_set(set));
    true
}

struct DirectSystem<'a> {
    index: usize,
    rule: &'a RuleRuntime,
    slots: &'a [usize],
    budget: Budget,
}

impl DirectSystem<'_> {
    fn run(
        &self,
        query: &DirectReadParam<'_, '_>,
        count: usize,
        tick: u64,
        state: &SimulationState,
    ) -> Result<RulePublication, RuntimeFault> {
        let compiled = self.rule.precompiled.as_ref().expect("checked template");
        let mut scratch = compiled.scratch();
        let mut timers = state.active_slice(&self.rule.id).iter().copied().peekable();
        let mut actions = ActionResult::default();
        let mut subjects = Vec::with_capacity(count);
        let mut error = None;
        let dynamic_error = |e| dynamic_fault(RuntimeStage::Observe, Some(&self.rule.id), None, e);
        let ordered = query
            .visit_ordered(count, |StableEntityId(id), entity, values| {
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
                let next_active = match compiled.evaluate_slots(
                    self.rule.kernel.as_ref(),
                    tick,
                    active,
                    self.slots.iter().map(|&slot| field_value(values[slot])),
                    &mut scratch,
                    &mut actions,
                ) {
                    Ok(next) => next,
                    Err(cause) => {
                        error = Some(RuntimeFault::Evaluation {
                            rule: self.rule.id.clone(),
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
            })
            .map_err(dynamic_error)?;
        if !ordered {
            // 不发布部分结果；表迁移后按稳定 ID 重排，仍复用同一预编译规则。
            let batch = query.read_batch_bounded(count).map_err(dynamic_error)?;
            if batch.subjects.len() != count {
                return Err(RuntimeFault::Internal(
                    "query membership changed during phase",
                ));
            }
            return evaluate_batch(self.index, self.rule, &batch, tick, state, self.budget);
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

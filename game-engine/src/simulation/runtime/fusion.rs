//! M8 求值系统融合候选：把同阶段、相同查询/读集合且触发兼容的连续规则
//! 编成固定容量（二元组）Bevy 求值批次。
//!
//! 候选显式启用且仅在安装期读取一次；默认保持每条规则独立系统。融合只在
//! 同一阶段内进行，只共享一次 Bevy 系统调度外壳：批次内仍对每条规则直接调用
//! [`super::evaluate_rule_at`]，各自读取冻结观察快照并通过原 `OnceLock` 槽位
//! 发布。观察、提交顺序、权限、规则身份与冲突/预算语义均保持不变；查询/读
//! 集合或触发计划不同的异构规则回退为独立系统。

use std::collections::BTreeSet;
use std::sync::Arc;

use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::prelude::{App, FixedUpdate, Res, Resource};

use super::{
    evaluate_rule_at, install, Budget, Frame, InstallError, RuleRuntime, RuntimeData, RuntimeSet,
    SharedObservation, SimulationState,
};
use crate::definition::{
    ActionPlan, CompiledSimulation, ConditionPlan, FieldId, RulePhase, StableTypeId, ValueExpr,
};
use crate::dynamic::DynamicWorld;

/// 求值批次策略；仅作为安装期配置资源读取，默认保持每规则独立系统。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FusionPolicy {
    /// 是否把兼容的连续规则编成固定二元组求值批次。
    pub fused_pairs: bool,
}

impl FusionPolicy {
    /// 默认参考路径（候选关闭，每规则独立系统）。
    pub const REFERENCE: Self = Self { fused_pairs: false };
    /// 显式启用兼容连续规则的固定二元组求值批次。
    pub const FUSED: Self = Self { fused_pairs: true };

    /// 候选是否启用。
    #[must_use]
    pub const fn enabled(self) -> bool {
        self.fused_pairs
    }
}

/// 显式以给定融合策略安装运行时；临时策略仅在安装期生效，安装后恢复调用方原有资源。
pub fn install_with_fusion_policy(
    app: &mut App,
    simulation: CompiledSimulation,
    budget: Budget,
    policy: FusionPolicy,
) -> Result<DynamicWorld, InstallError> {
    let previous = app.world_mut().remove_resource::<FusionPolicy>();
    app.world_mut().insert_resource(policy);
    let result = install(app, simulation, budget);
    let _ = app.world_mut().remove_resource::<FusionPolicy>();
    if let Some(previous) = previous {
        app.world_mut().insert_resource(previous);
    }
    result
}

const BATCH_CAPACITY: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EvalBatch {
    Single(usize),
    Pair(usize, usize),
}

#[derive(PartialEq, Eq)]
struct QueryReadKey {
    required: BTreeSet<StableTypeId>,
    reads: BTreeSet<(StableTypeId, FieldId)>,
}

fn collect_reads(expression: &ValueExpr, reads: &mut BTreeSet<(StableTypeId, FieldId)>) {
    if let ValueExpr::Field(address) = expression {
        reads.insert((address.component_id, address.field_id));
    }
}

fn query_read_key(rule: &RuleRuntime) -> QueryReadKey {
    let required: BTreeSet<StableTypeId> = rule
        .plan
        .query
        .all
        .iter()
        .map(|item| item.type_id)
        .collect();
    let mut reads = BTreeSet::new();
    for condition in &rule.plan.when {
        let (left, right) = match condition {
            ConditionPlan::Eq { left, right }
            | ConditionPlan::Lt { left, right }
            | ConditionPlan::Lte { left, right } => (left, right),
        };
        collect_reads(left, &mut reads);
        collect_reads(right, &mut reads);
    }
    for action in &rule.plan.actions {
        match action {
            ActionPlan::StepTowardI32 {
                write,
                target,
                step,
            } => {
                reads.insert((write.component_id, write.field_id));
                collect_reads(target, &mut reads);
                collect_reads(step, &mut reads);
            }
            ActionPlan::HostRequest { .. } => {}
        }
    }
    QueryReadKey { required, reads }
}

/// 两条连续规则不能共享求值批次的真实阻塞原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FusionBlocker {
    Phase,
    Trigger,
    QueryComponents,
    ReadSet,
}

impl FusionBlocker {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Phase => "阶段不同",
            Self::Trigger => "触发计划不同",
            Self::QueryComponents => "查询必需组件不同",
            Self::ReadSet => "完整读集合不同（含 step_toward_i32 写字段隐式读取）",
        }
    }
}

/// 返回两条规则不能共享求值批次的真实原因；`None` 表示可配成融合二元组。
/// 条件与动作仍由各自规则计划独立求值，提交阶段排序与冲突检查不变。
pub(super) fn fusion_blocker(
    phase: RulePhase,
    first: &RuleRuntime,
    second: &RuleRuntime,
) -> Option<FusionBlocker> {
    if first.phase != phase || second.phase != phase {
        return Some(FusionBlocker::Phase);
    }
    if first.plan.trigger != second.plan.trigger {
        return Some(FusionBlocker::Trigger);
    }
    let first_key = query_read_key(first);
    let second_key = query_read_key(second);
    if first_key.required != second_key.required {
        return Some(FusionBlocker::QueryComponents);
    }
    if first_key.reads != second_key.reads {
        return Some(FusionBlocker::ReadSet);
    }
    None
}

fn compatible(phase: RulePhase, first: &RuleRuntime, second: &RuleRuntime) -> bool {
    fusion_blocker(phase, first, second).is_none()
}

pub(super) fn plan_batches(
    phase: RulePhase,
    indices: &[usize],
    rules: &[RuleRuntime],
    policy: FusionPolicy,
) -> Vec<EvalBatch> {
    let mut batches = Vec::with_capacity(indices.len());
    if !policy.enabled() {
        batches.extend(indices.iter().copied().map(EvalBatch::Single));
        return batches;
    }
    let mut cursor = 0;
    while let Some(&first) = indices.get(cursor) {
        let second = indices.get(cursor + BATCH_CAPACITY - 1).copied();
        let pair = second.filter(|&second| {
            rules
                .get(first)
                .zip(rules.get(second))
                .is_some_and(|(a, b)| compatible(phase, a, b))
        });
        if let Some(second) = pair {
            batches.push(EvalBatch::Pair(first, second));
            cursor += BATCH_CAPACITY;
        } else {
            batches.push(EvalBatch::Single(first));
            cursor += 1;
        }
    }
    batches
}

pub(super) fn install_phase(
    app: &mut App,
    phase: RulePhase,
    runtime_set: RuntimeSet,
    indices: &[usize],
) {
    let (policy, rules) = {
        let world = app.world();
        let policy = world
            .get_resource::<FusionPolicy>()
            .copied()
            .unwrap_or_default();
        let rules = Arc::clone(&world.resource::<RuntimeData>().rules);
        (policy, rules)
    };
    if super::direct::eligible(indices, &rules, policy) {
        return;
    }
    for batch in plan_batches(phase, indices, &rules, policy) {
        match batch {
            EvalBatch::Single(index) => install_single(app, phase, runtime_set, index),
            EvalBatch::Pair(first, second) => {
                install_pair(app, phase, runtime_set, first, second);
            }
        }
    }
}

fn install_single(app: &mut App, phase: RulePhase, runtime_set: RuntimeSet, index: usize) {
    let evaluate_system = move |data: Res<RuntimeData>,
                                observation: Res<SharedObservation>,
                                simulation_state: Res<SimulationState>,
                                frame: Res<Frame>| {
        if !simulation_state.phase_ready(phase) {
            return;
        }
        let result = evaluate_rule_at(index, phase, &data, &observation, &simulation_state);
        if let Some(slot) = frame.slots.get(index) {
            slot.publish(result);
        }
    };
    app.add_systems(FixedUpdate, evaluate_system.in_set(runtime_set));
}

fn install_pair(
    app: &mut App,
    phase: RulePhase,
    runtime_set: RuntimeSet,
    first: usize,
    second: usize,
) {
    let evaluate_system = move |data: Res<RuntimeData>,
                                observation: Res<SharedObservation>,
                                simulation_state: Res<SimulationState>,
                                frame: Res<Frame>| {
        if !simulation_state.phase_ready(phase) {
            return;
        }
        let first_result = evaluate_rule_at(first, phase, &data, &observation, &simulation_state);
        let second_result = evaluate_rule_at(second, phase, &data, &observation, &simulation_state);
        if let Some(slot) = frame.slots.get(first) {
            slot.publish(first_result);
        }
        if let Some(slot) = frame.slots.get(second) {
            slot.publish(second_result);
        }
    };
    app.add_systems(FixedUpdate, evaluate_system.in_set(runtime_set));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::rules::RuleCapabilities;
    use crate::definition::{DeclarationFile, HostAuthorization};
    use crate::dynamic::DynamicValue;
    use crate::identity::StableEntityId;
    use crate::modding::{preflight_api4, ManifestInput};
    use crate::simulation::eval::precompiled::EvalPolicy;
    use crate::simulation::runtime::{capture, pause, restore_candidate, resume, state};
    use crate::simulation::{RuntimeFault, RuntimeStage};
    use bevy::prelude::{Entity, MinimalPlugins, World};

    const ENGINE_MANIFEST: &str = include_str!("../../../tests/fixtures/incubator/engine/mod.json");
    const ENGINE_IDENTITY: &str =
        include_str!("../../../tests/fixtures/incubator/engine/data/identity.jsonc");
    const LAB_COMPONENTS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/components.jsonc");
    const LAB_PROTOTYPES: &str =
        include_str!("../../../tests/fixtures/incubator/lab/data/prototypes.jsonc");
    const LAB_VIEWS: &str =
        include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

    const THERMAL: StableTypeId = StableTypeId::new(7001);
    const HEATER: StableTypeId = StableTypeId::new(7002);

    const RULE_TEMPLATE: &str = r#"{
      "id": "__ID__",
      "phase": "__PHASE__",
      "priority": __PRIORITY__,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": { "all": [
        { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
        __COND__
      ] },
      "trigger": { "kind": "interval", "ticks": __TICKS__ },
      "actions": [{
        "op": "core:step_toward_i32",
        "write": "lab:thermal.current_mc",
        "target": { "field": "lab:thermal.target_mc" },
        "step": { "field": "lab:heater.step_mc" }
      }]
    }"#;

    const COND_FORWARD: &str = r#"{ "op": "core:lt", "left": { "field": "lab:thermal.current_mc" }, "right": { "field": "lab:thermal.target_mc" } }"#;
    const COND_REVERSED: &str = r#"{ "op": "core:lt", "left": { "field": "lab:thermal.target_mc" }, "right": { "field": "lab:thermal.current_mc" } }"#;

    fn rule(id: &str, phase: &str, priority: i16, ticks: u32, condition: &str) -> String {
        RULE_TEMPLATE
            .replace("__ID__", id)
            .replace("__PHASE__", phase)
            .replace("__PRIORITY__", &priority.to_string())
            .replace("__TICKS__", &ticks.to_string())
            .replace("__COND__", condition)
    }

    fn simulation_source(definitions: &[String]) -> String {
        format!(
            r#"{{"schema": 2, "definitions": [{}], "overrides": []}}"#,
            definitions.join(",")
        )
    }

    fn compile(source: &str) -> CompiledSimulation {
        let manifest = r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc","data/prototypes.jsonc"],"rules":["rules/fusion.jsonc"],"views":["views/thermal.jsonc"]}"#;
        let mut capabilities = RuleCapabilities::with_core_ops();
        capabilities.enable_reaction();
        preflight_api4(&[
            ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
            ManifestInput::new("lab/mod.json", manifest),
        ])
        .expect("preflight fusion fixture")
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/fusion.jsonc", source)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &capabilities,
        )
        .expect("compile fusion fixture")
    }

    fn two_phase_simulation() -> CompiledSimulation {
        compile(&simulation_source(&[
            rule("lab:sim_a", "engine:simulate", 0, 5, COND_FORWARD),
            rule("lab:sim_b", "engine:simulate", 0, 5, COND_REVERSED),
            rule("lab:react_a", "engine:reaction", 0, 5, COND_FORWARD),
            rule("lab:react_b", "engine:reaction", 0, 5, COND_REVERSED),
        ]))
    }

    fn conflicting_simulation() -> CompiledSimulation {
        compile(&simulation_source(&[
            rule("lab:sim_a", "engine:simulate", 0, 5, COND_FORWARD),
            rule("lab:sim_b", "engine:simulate", 0, 5, COND_FORWARD),
        ]))
    }

    struct Host {
        app: App,
        dynamic: DynamicWorld,
        entity: Entity,
        stable: StableEntityId,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Trace {
        tick: u64,
        fault: Option<RuntimeFault>,
        current: i32,
        target: i32,
        step: i32,
        enabled: bool,
        dues: Vec<(u64, String, u64)>,
    }

    impl Host {
        fn new(
            simulation: CompiledSimulation,
            budget: Budget,
            policy: Option<FusionPolicy>,
        ) -> Self {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            let dynamic = match policy {
                Some(policy) => install_with_fusion_policy(&mut app, simulation, budget, policy)
                    .expect("install fused runtime"),
                None => install(&mut app, simulation, budget).expect("install reference runtime"),
            };
            app.finish();
            app.cleanup();
            let (entity, stable) = dynamic
                .spawn_from_prototype(app.world_mut(), "lab:incubator")
                .expect("spawn subject");
            Self {
                app,
                dynamic,
                entity,
                stable,
            }
        }

        fn restored(
            snapshot: &crate::snapshot::GlobalSnapshot,
            simulation: CompiledSimulation,
            budget: Budget,
            policy: Option<FusionPolicy>,
        ) -> Self {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            match policy {
                Some(policy) => {
                    install_with_fusion_policy(&mut app, simulation, budget, policy)
                        .expect("install fused candidate");
                }
                None => {
                    install(&mut app, simulation, budget).expect("install reference candidate");
                }
            }
            app.finish();
            app.cleanup();
            let (app, dynamic) = restore_candidate(snapshot, app).expect("restore candidate");
            let stable = snapshot.entities[0].id;
            let entity = find_subject(app.world(), stable);
            Self {
                app,
                dynamic,
                entity,
                stable,
            }
        }

        fn step(&mut self) {
            self.app.world_mut().run_schedule(FixedUpdate);
        }

        fn read(&self, component: StableTypeId, field: u32) -> DynamicValue {
            self.dynamic
                .read_field(
                    self.app.world(),
                    self.entity,
                    component,
                    FieldId::new(field),
                )
                .expect("read dynamic field")
        }

        fn trace(&self) -> Trace {
            let simulation = state(self.app.world()).expect("simulation state");
            let current = match self.read(THERMAL, 1) {
                DynamicValue::I32(value) => value,
                other => panic!("current_mc type {other:?}"),
            };
            let target = match self.read(THERMAL, 2) {
                DynamicValue::I32(value) => value,
                other => panic!("target_mc type {other:?}"),
            };
            let step = match self.read(HEATER, 2) {
                DynamicValue::I32(value) => value,
                other => panic!("step_mc type {other:?}"),
            };
            let enabled = match self.read(HEATER, 1) {
                DynamicValue::Bool(value) => value,
                other => panic!("enabled type {other:?}"),
            };
            Trace {
                tick: simulation.tick(),
                fault: simulation.fault().cloned(),
                current,
                target,
                step,
                enabled,
                dues: simulation
                    .dues()
                    .map(|(stable, rule, due)| (stable, rule.to_string(), due))
                    .collect(),
            }
        }
    }

    fn find_subject(world: &World, stable: StableEntityId) -> Entity {
        world
            .iter_entities()
            .find_map(|entity| {
                (entity.get::<StableEntityId>() == Some(&stable)).then_some(entity.id())
            })
            .expect("find restored subject")
    }

    #[test]
    fn factory_emits_one_system_per_operator_in_each_phase() {
        use bevy::ecs::schedule::{Schedules, SystemSet};
        let simulation = two_phase_simulation();
        let mut host = Host::new(simulation.clone(), Budget::default(), None);
        let mut fused = Host::new(simulation, Budget::default(), Some(FusionPolicy::FUSED));
        host.step();
        fused.step();
        for (instance, expected) in [(&host, 2), (&fused, 1)] {
            let schedules = instance.app.world().resource::<Schedules>();
            let graph = schedules.get(FixedUpdate).unwrap().graph();
            for set in [RuntimeSet::SimulateEvaluate, RuntimeSet::ReactionEvaluate] {
                assert_eq!(graph.systems_in_set(set.intern()).unwrap().len(), expected);
            }
        }
        assert_eq!(host.trace(), fused.trace());
    }

    #[test]
    fn fused_pairs_match_reference_each_tick_with_pause_resume() {
        let simulation = two_phase_simulation();
        let mut reference = Host::new(simulation.clone(), Budget::default(), None);
        let mut fused = Host::new(
            simulation.clone(),
            Budget::default(),
            Some(FusionPolicy::FUSED),
        );
        assert!(fused.app.world().get_resource::<FusionPolicy>().is_none());

        for tick in 1..=12u64 {
            if tick == 4 || tick == 8 {
                assert!(pause(reference.app.world_mut()));
                assert!(pause(fused.app.world_mut()));
                for _ in 0..2 {
                    reference.step();
                    fused.step();
                    assert_eq!(fused.trace(), reference.trace(), "paused tick {tick}");
                }
                assert!(resume(reference.app.world_mut()));
                assert!(resume(fused.app.world_mut()));
            }
            reference.step();
            fused.step();
            // 安装后修改策略资源不能切换已冻结的求值批次。
            fused
                .app
                .world_mut()
                .insert_resource(FusionPolicy::REFERENCE);
            assert_eq!(fused.trace(), reference.trace(), "tick {tick}");
        }
        let final_trace = fused.trace();
        assert_eq!(final_trace.tick, 12);
        assert_eq!(final_trace.fault, None);
        assert_eq!(final_trace.current, 20_500);
        assert_eq!(final_trace.step, 250);
    }

    #[test]
    fn fused_pair_conflict_matches_reference() {
        let simulation = conflicting_simulation();
        let mut reference = Host::new(simulation.clone(), Budget::default(), None);
        let mut fused = Host::new(simulation, Budget::default(), Some(FusionPolicy::FUSED));
        for _ in 0..7 {
            reference.step();
            fused.step();
            assert_eq!(fused.trace(), reference.trace());
        }
        let trace = fused.trace();
        assert_eq!(trace.tick, 5);
        assert_eq!(trace.current, 20_000);
        assert_eq!(
            trace.fault,
            Some(RuntimeFault::DuplicateWrite {
                stable_id: fused.stable.0,
                component_id: THERMAL,
                field_id: FieldId::new(1),
            })
        );
    }

    #[test]
    fn fused_pair_budget_faults_match_reference() {
        for (limit, stage, actual) in [(0, RuntimeStage::Evaluate, 1), (1, RuntimeStage::Commit, 2)]
        {
            let budget = Budget::new(8, 16, limit);
            let simulation = conflicting_simulation();
            let mut reference = Host::new(simulation.clone(), budget, None);
            let mut fused = Host::new(simulation, budget, Some(FusionPolicy::FUSED));
            for _ in 0..7 {
                reference.step();
                fused.step();
                assert_eq!(fused.trace(), reference.trace(), "budget {limit}");
            }
            let trace = fused.trace();
            assert_eq!(trace.tick, 5);
            assert_eq!(trace.current, 20_000);
            assert_eq!(
                trace.fault,
                Some(RuntimeFault::BudgetExceeded {
                    stage,
                    resource: "commands",
                    limit,
                    actual,
                })
            );
        }
    }

    #[test]
    fn fused_pair_capture_restore_matches_reference() {
        let simulation = two_phase_simulation();
        let budget = Budget::default();
        let mut reference = Host::new(simulation.clone(), budget, None);
        for _ in 0..6 {
            reference.step();
        }
        let snapshot = capture(reference.app.world()).expect("capture reference");
        let mut future = Vec::with_capacity(6);
        for _ in 0..6 {
            reference.step();
            future.push(reference.trace());
        }

        let mut fused = Host::new(simulation.clone(), budget, Some(FusionPolicy::FUSED));
        let mut fused_snapshot = None;
        for _ in 0..6 {
            fused.step();
            fused_snapshot = Some(capture(fused.app.world()).expect("capture fused"));
        }
        assert_eq!(fused_snapshot.as_ref(), Some(&snapshot));
        for expected in &future {
            fused.step();
            assert_eq!(&fused.trace(), expected);
        }

        for policy in [None, Some(FusionPolicy::FUSED)] {
            let mut restored = Host::restored(&snapshot, simulation.clone(), budget, policy);
            for expected in &future {
                restored.step();
                assert_eq!(&restored.trace(), expected);
            }
            assert_eq!(restored.trace(), reference.trace());
        }
    }

    #[test]
    fn planner_keeps_phases_triggers_and_heterogeneous_rules_separate() {
        let simulation = compile(&simulation_source(&[
            rule("lab:sim_a", "engine:simulate", 0, 5, COND_FORWARD),
            rule("lab:sim_b", "engine:simulate", 0, 5, COND_REVERSED),
            rule("lab:sim_c", "engine:simulate", 0, 7, COND_FORWARD),
            rule("lab:react_a", "engine:reaction", 0, 5, COND_FORWARD),
        ]));
        let rules: Vec<RuleRuntime> = simulation
            .rules()
            .rules()
            .map(|plan| super::super::build_rule_runtime(plan, EvalPolicy::default()))
            .collect();
        assert_eq!(
            rules
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lab:react_a", "lab:sim_a", "lab:sim_b", "lab:sim_c"]
        );
        let simulate_indices: Vec<usize> = (0..rules.len())
            .filter(|&index| rules[index].phase == RulePhase::EngineSimulate)
            .collect();
        let reaction_indices: Vec<usize> = (0..rules.len())
            .filter(|&index| rules[index].phase == RulePhase::EngineReaction)
            .collect();
        assert_eq!(simulate_indices, vec![1, 2, 3]);
        assert_eq!(reaction_indices, vec![0]);
        assert_eq!(
            plan_batches(
                RulePhase::EngineSimulate,
                &simulate_indices,
                &rules,
                FusionPolicy::FUSED,
            ),
            vec![EvalBatch::Pair(1, 2), EvalBatch::Single(3)]
        );
        assert_eq!(
            plan_batches(
                RulePhase::EngineReaction,
                &reaction_indices,
                &rules,
                FusionPolicy::FUSED,
            ),
            vec![EvalBatch::Single(0)]
        );
        assert_eq!(
            plan_batches(
                RulePhase::EngineSimulate,
                &simulate_indices,
                &rules,
                FusionPolicy::REFERENCE,
            ),
            vec![
                EvalBatch::Single(1),
                EvalBatch::Single(2),
                EvalBatch::Single(3)
            ]
        );
    }
}

use super::*;
use crate::definition::rules::RuleCapabilities;
use crate::definition::{DeclarationFile, HostAuthorization};
use crate::dynamic::DynamicValue;
use crate::identity::StableEntityId;
use crate::modding::{preflight_api4, ManifestInput};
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
const LAB_VIEWS: &str = include_str!("../../../tests/fixtures/incubator/lab/views/thermal.jsonc");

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
    let manifest = r#"{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc","data/prototypes.jsonc"],"rules":["rules/factory.jsonc"],"views":["views/thermal.jsonc"]}"#;
    let mut capabilities = RuleCapabilities::with_core_ops();
    capabilities.enable_reaction();
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", manifest),
    ])
    .expect("preflight factory fixture")
    .compile_simulation(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ],
        &[DeclarationFile::new("lab", "rules/factory.jsonc", source)],
        &[DeclarationFile::new(
            "lab",
            "views/thermal.jsonc",
            LAB_VIEWS,
        )],
        &HostAuthorization::with_stable_entity_id(),
        &capabilities,
    )
    .expect("compile factory fixture")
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
    fn new(simulation: CompiledSimulation, budget: Budget, reference: bool) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if reference {
            app.insert_resource(ReferenceWorld);
        }
        let dynamic = install(&mut app, simulation, budget).unwrap();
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
        reference: bool,
    ) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if reference {
            app.insert_resource(ReferenceWorld);
        }
        install(&mut app, simulation, budget).unwrap();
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
        .find_map(|entity| (entity.get::<StableEntityId>() == Some(&stable)).then_some(entity.id()))
        .expect("find restored subject")
}

#[test]
fn factory_emits_one_system_per_operator_in_each_phase() {
    use bevy::ecs::schedule::{Schedules, SystemSet};
    let simulation = two_phase_simulation();
    let mut host = Host::new(simulation.clone(), Budget::default(), true);
    let mut jit = Host::new(simulation, Budget::default(), false);
    host.step();
    jit.step();
    for (instance, expected) in [(&host, 2), (&jit, 2)] {
        let schedules = instance.app.world().resource::<Schedules>();
        let graph = schedules.get(FixedUpdate).unwrap().graph();
        for set in [RuntimeSet::SimulateEvaluate, RuntimeSet::ReactionEvaluate] {
            assert_eq!(graph.systems_in_set(set.intern()).unwrap().len(), expected);
        }
    }
    assert_eq!(host.trace(), jit.trace());
}

#[test]
fn jit_systems_match_reference_each_tick_with_pause_resume() {
    let simulation = two_phase_simulation();
    let mut reference = Host::new(simulation.clone(), Budget::default(), true);
    let mut jit = Host::new(simulation.clone(), Budget::default(), false);

    for tick in 1..=12u64 {
        if tick == 4 || tick == 8 {
            assert!(pause(reference.app.world_mut()));
            assert!(pause(jit.app.world_mut()));
            for _ in 0..2 {
                reference.step();
                jit.step();
                assert_eq!(jit.trace(), reference.trace(), "paused tick {tick}");
            }
            assert!(resume(reference.app.world_mut()));
            assert!(resume(jit.app.world_mut()));
        }
        reference.step();
        jit.step();
        assert_eq!(jit.trace(), reference.trace(), "tick {tick}");
    }
    let final_trace = jit.trace();
    assert_eq!(final_trace.tick, 12);
    assert_eq!(final_trace.fault, None);
    assert_eq!(final_trace.current, 20_500);
    assert_eq!(final_trace.step, 250);
}

#[test]
fn jit_conflict_matches_reference() {
    let simulation = conflicting_simulation();
    let mut reference = Host::new(simulation.clone(), Budget::default(), true);
    let mut jit = Host::new(simulation, Budget::default(), false);
    for _ in 0..7 {
        reference.step();
        jit.step();
        assert_eq!(jit.trace(), reference.trace());
    }
    let trace = jit.trace();
    assert_eq!(trace.tick, 5);
    assert_eq!(trace.current, 20_000);
    assert_eq!(
        trace.fault,
        Some(RuntimeFault::DuplicateWrite {
            stable_id: jit.stable.0,
            component_id: THERMAL,
            field_id: FieldId::new(1),
        })
    );
}

#[test]
fn jit_budget_faults_match_reference() {
    for (limit, stage, actual) in [(0, RuntimeStage::Evaluate, 1), (1, RuntimeStage::Commit, 2)] {
        let budget = Budget::new(8, 16, limit);
        let simulation = conflicting_simulation();
        let mut reference = Host::new(simulation.clone(), budget, true);
        let mut jit = Host::new(simulation, budget, false);
        for _ in 0..7 {
            reference.step();
            jit.step();
            assert_eq!(jit.trace(), reference.trace(), "budget {limit}");
        }
        let trace = jit.trace();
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
fn jit_capture_restore_matches_reference() {
    let simulation = two_phase_simulation();
    let budget = Budget::default();
    let mut reference = Host::new(simulation.clone(), budget, true);
    for _ in 0..6 {
        reference.step();
    }
    let snapshot = capture(reference.app.world()).expect("capture reference");
    let mut future = Vec::with_capacity(6);
    for _ in 0..6 {
        reference.step();
        future.push(reference.trace());
    }

    let mut jit = Host::new(simulation.clone(), budget, false);
    let mut jit_snapshot = None;
    for _ in 0..6 {
        jit.step();
        jit_snapshot = Some(capture(jit.app.world()).expect("capture jit"));
    }
    assert_eq!(jit_snapshot.as_ref(), Some(&snapshot));
    for expected in &future {
        jit.step();
        assert_eq!(&jit.trace(), expected);
    }

    for policy in [true, false] {
        let mut restored = Host::restored(&snapshot, simulation.clone(), budget, policy);
        for expected in &future {
            restored.step();
            assert_eq!(&restored.trace(), expected);
        }
        assert_eq!(restored.trace(), reference.trace());
    }
}

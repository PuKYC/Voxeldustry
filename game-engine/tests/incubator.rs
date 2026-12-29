//! RFC §5 唯一标准数据包夹具：API4 清单、声明、规则、视图与可见性。

use bevy::ecs::schedule::{MultiThreadedExecutor, SingleThreadedExecutor};
use bevy::prelude::{App, Component, Entity, FixedUpdate, MinimalPlugins, World};
use game_engine::{
    definition::{
        views, Access, ActionPlan, Audience, CompiledSimulation, ConditionPlan, DeclarationFile,
        Diagnostic, FieldId, FieldValue, HostAuthorization, RuleCapabilities, RuleOp, RulePhase,
        StableTypeId, TriggerPlan, ValueExpr,
    },
    dynamic::{DynamicError, DynamicValue, DynamicWorld},
    identity::StableEntityId,
    modding::{preflight_api4, Api4Preflight, ManifestInput},
    simulation::{
        install, pause, resume,
        runtime::{capture, restore},
        state, Budget, InstallError, RuntimeFault, RuntimeStage, SimulationState,
    },
    snapshot::{FieldValue as SnapshotFieldValue, GlobalSnapshot, RuleTimer, SnapshotSlotStore},
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ENGINE_MANIFEST: &str = include_str!("fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str = include_str!("fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str = include_str!("fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str = include_str!("fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("fixtures/incubator/lab/views/thermal.jsonc");

fn incubator_preflight() -> Api4Preflight {
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("§5.1 清单预检必须成功")
}

fn incubator_declarations() -> Vec<DeclarationFile> {
    // 调用者顺序故意打乱，编译仍按清单顺序完成。
    vec![
        DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
        DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
    ]
}

fn incubator_rules() -> Vec<DeclarationFile> {
    vec![DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)]
}

fn incubator_views() -> Vec<DeclarationFile> {
    vec![DeclarationFile::new(
        "lab",
        "views/thermal.jsonc",
        LAB_VIEWS,
    )]
}

/// 后续 M2 测试复用：按给定规则文件/能力走唯一高层装配入口。
fn load_incubator_with(
    rules: &[DeclarationFile],
    capabilities: &RuleCapabilities,
) -> Result<CompiledSimulation, Diagnostic> {
    incubator_preflight().compile_simulation(
        &incubator_declarations(),
        rules,
        &incubator_views(),
        &HostAuthorization::with_stable_entity_id(),
        capabilities,
    )
}

fn load_incubator() -> CompiledSimulation {
    load_incubator_with(&incubator_rules(), &RuleCapabilities::with_core_ops())
        .expect("§5 标准夹具必须通过唯一装配入口")
}

#[test]
fn section_5_incubator_compiles_definition_rules_views_and_filters_access() {
    let preflight = incubator_preflight();
    assert_eq!(preflight.order(), ["engine", "lab"]);
    assert!(preflight.trusted_engine_present());
    assert!(preflight
        .check_declaration_reference("lab", "engine:identity")
        .is_ok());
    assert!(preflight
        .check_declaration_reference("lab", "lab:thermal")
        .is_ok());
    let lab = preflight.manifest("lab").unwrap();
    assert_eq!(
        lab.declarations,
        ["data/components.jsonc", "data/prototypes.jsonc"]
    );
    assert_eq!(lab.rules, ["rules/heat.jsonc"]);
    assert_eq!(lab.views, ["views/thermal.jsonc"]);

    let compiled = load_incubator();

    // §5.1-5.2 定义与稳定字段 ID。
    let definition = compiled.definition();
    assert_eq!(definition.components().count(), 3);
    assert_eq!(definition.prototypes().count(), 1);
    assert!(definition.prototype("lab:incubator").is_some());
    let thermal = definition.component("lab:thermal").unwrap();
    assert_eq!(thermal.field("current_mc").unwrap().id, FieldId::new(1));
    assert_eq!(thermal.field("target_mc").unwrap().id, FieldId::new(2));
    let heater = definition.component("lab:heater").unwrap();
    assert_eq!(heater.field("enabled").unwrap().id, FieldId::new(1));
    assert_eq!(heater.field("step_mc").unwrap().id, FieldId::new(2));

    // §5.3 规则：触发周期、条件字段与写入地址/字段 ID。
    let rule = compiled.rules().rule("lab:heat").unwrap();
    assert_eq!(rule.phase, RulePhase::EngineSimulate);
    assert_eq!(rule.trigger, TriggerPlan::Interval { ticks: 5 });
    assert_eq!(rule.query.all.len(), 2);
    assert_eq!(rule.query.all[0].id, "lab:thermal");
    assert_eq!(rule.query.all[0].type_id.get(), 7001);
    assert_eq!(rule.query.all[1].id, "lab:heater");
    assert_eq!(rule.query.all[1].type_id.get(), 7002);
    let ConditionPlan::Eq { left, .. } = &rule.when[0] else {
        panic!("第一条条件必须是 eq");
    };
    let ValueExpr::Field(enabled) = left else {
        panic!("enabled 必须解析成字段");
    };
    assert_eq!(enabled.component, "lab:heater");
    assert_eq!(enabled.component_id.get(), 7002);
    assert_eq!(enabled.field, "enabled");
    assert_eq!(enabled.field_id, FieldId::new(1));
    let ConditionPlan::Lt { left, right } = &rule.when[1] else {
        panic!("第二条条件必须是 lt");
    };
    let ValueExpr::Field(current) = left else {
        panic!("current_mc 必须解析成字段");
    };
    let ValueExpr::Field(target) = right else {
        panic!("target_mc 必须解析成字段");
    };
    assert_eq!(current.field_id, FieldId::new(1));
    assert_eq!(target.field_id, FieldId::new(2));
    let ActionPlan::StepTowardI32 {
        write,
        target,
        step,
    } = &rule.actions[0]
    else {
        panic!("§5.3 动作必须是 step_toward_i32");
    };
    assert_eq!(write.component, "lab:thermal");
    assert_eq!(write.component_id.get(), 7001);
    assert_eq!(write.field, "current_mc");
    assert_eq!(write.field_id, FieldId::new(1));
    assert_eq!(write.access, Access::ReadWrite);
    let ValueExpr::Field(target_field) = target else {
        panic!("target 必须解析成字段");
    };
    assert_eq!(target_field.component_id.get(), 7001);
    assert_eq!(target_field.field_id, FieldId::new(2));
    let ValueExpr::Field(step_field) = step else {
        panic!("step 必须解析成字段");
    };
    assert_eq!(step_field.component, "lab:heater");
    assert_eq!(step_field.component_id.get(), 7002);
    assert_eq!(step_field.field_id, FieldId::new(2));
    assert_eq!(step_field.min, Some(1));

    // §5.4 视图与可见性，权威定义不受视图编译影响。
    let view = compiled.views().view("lab:thermal").unwrap();
    let replication = view.replication.as_ref().unwrap();
    assert_eq!(replication.fields.len(), 2);
    assert_eq!(replication.fields[0].name, "current_mc");
    assert_eq!(replication.fields[0].audience, Audience::Subscribers);
    assert_eq!(replication.fields[1].name, "target_mc");
    assert_eq!(replication.fields[1].audience, Audience::Owner);

    let presentation = view.presentation.as_ref().unwrap();
    assert_eq!(presentation.fields.len(), 2);
    let temperature = &presentation.fields[0];
    assert_eq!(temperature.audience, Audience::Subscribers);
    assert_eq!(
        temperature.display_value(FieldValue::I32(20250)),
        Some(20.25)
    );
    assert_eq!(
        temperature.display_value(FieldValue::I32(20000)),
        Some(20.0)
    );
    let setpoint = &presentation.fields[1];
    assert_eq!(setpoint.alias, "setpoint_c");
    let setpoint_c = setpoint.display_value(FieldValue::I32(20500)).unwrap();
    assert!((setpoint_c - 20.5).abs() < 1e-6, "{setpoint_c}");

    // 所有者同时具有订阅权：两个复制字段与两个展示字段均可见。
    let owner = views::visible_view(view, true, true).unwrap();
    assert_eq!(owner.replication.len(), 2);
    assert_eq!(owner.presentation.len(), 2);

    // 普通订阅者只能看到 subscribers 字段；所有权撤销立即隐藏 owner 字段。
    let subscriber = views::visible_view(view, true, false).unwrap();
    assert_eq!(subscriber.replication.len(), 1);
    assert_eq!(subscriber.replication[0].name, "current_mc");
    assert_eq!(subscriber.presentation.len(), 1);
    assert_eq!(subscriber.presentation[0].alias, "temperature_c");
    let revoked = views::visible_view(view, true, false).unwrap();
    assert!(revoked
        .presentation
        .iter()
        .all(|field| field.alias != "setpoint_c"));

    // 未订阅者一律拒绝；lab:heater.step_mc 不进入任何视图且 server_only 永不可见。
    assert_eq!(
        views::visible_view(view, false, true).unwrap_err(),
        views::ViewAccessError::NotSubscribed
    );
    assert!(compiled.views().view("lab:heater").is_none());
    assert!(!views::field_visible(Audience::ServerOnly, true, true));
}

#[test]
fn compile_simulation_rejects_missing_rules_and_unauthorized_operations() {
    let missing = load_incubator_with(&[], &RuleCapabilities::with_core_ops()).unwrap_err();
    assert_eq!(missing.package, "lab");
    assert_eq!(missing.file, "rules/heat.jsonc");
    assert_eq!(missing.field, "rules");
    assert!(missing.message.contains("缺少"), "{missing}");

    let mut limited = RuleCapabilities::new();
    limited.register(RuleOp::Eq).register(RuleOp::Lt);
    let error = load_incubator_with(&incubator_rules(), &limited).unwrap_err();
    assert_eq!(error.package, "lab");
    assert_eq!(error.file, "rules/heat.jsonc");
    assert_eq!(error.field, "definitions[0].actions[0].op");
    assert!(error.message.contains("能力允许列表"), "{error}");
}

const THERMAL: StableTypeId = StableTypeId::new(7001);
const HEATER: StableTypeId = StableTypeId::new(7002);
const HEAT_RULE: &str = "lab:heat";
const HEAT_RULE_B: &str = "lab:heat_b";
const HEATER_STEP_RULE: &str = "lab:heater_step";

#[derive(Component)]
struct OriginalWorldOnlyPrewarm;

#[derive(Clone, Copy)]
enum ExecutorMode {
    Single,
    Multi,
}

struct IncubatorHost {
    app: App,
    dynamic: DynamicWorld,
    entity: Entity,
    stable: StableEntityId,
}

impl IncubatorHost {
    fn new(simulation: CompiledSimulation, budget: Budget, executor: ExecutorMode) -> Self {
        Self::build(simulation, budget, executor, false)
    }

    fn new_with_perturbed_registration(
        simulation: CompiledSimulation,
        budget: Budget,
        executor: ExecutorMode,
    ) -> Self {
        Self::build(simulation, budget, executor, true)
    }

    fn build(
        simulation: CompiledSimulation,
        budget: Budget,
        executor: ExecutorMode,
        prewarm_registration: bool,
    ) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if prewarm_registration {
            let world = app.world_mut();
            let _ = world.register_component::<OriginalWorldOnlyPrewarm>();
            let _ = world.register_component::<StableEntityId>();
        }
        let dynamic = install(&mut app, simulation, budget).expect("install runtime");
        match executor {
            ExecutorMode::Single => {
                app.edit_schedule(FixedUpdate, |schedule| {
                    schedule.set_executor(SingleThreadedExecutor::new());
                });
            }
            ExecutorMode::Multi => {
                app.edit_schedule(FixedUpdate, |schedule| {
                    schedule.set_executor(MultiThreadedExecutor::new());
                });
            }
        }
        app.finish();
        app.cleanup();
        let (entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .expect("spawn prototype");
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

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            self.step();
        }
    }

    fn status(&self) -> &SimulationState {
        state(self.app.world()).expect("installed simulation state")
    }

    fn tick(&self) -> u64 {
        self.status().tick()
    }

    fn due(&self, rule_id: &str) -> Option<u64> {
        self.status().due(self.stable.0, rule_id)
    }

    fn fault(&self) -> Option<&RuntimeFault> {
        self.status().fault()
    }

    fn temperature_of(&self, entity: Entity) -> i32 {
        match self
            .dynamic
            .read_field(self.app.world(), entity, THERMAL, FieldId::new(1))
            .expect("read current_mc")
        {
            DynamicValue::I32(value) => value,
            other => panic!("current_mc 应为 i32，实际为 {other:?}"),
        }
    }

    fn temperature(&self) -> i32 {
        self.temperature_of(self.entity)
    }

    fn write_step(&mut self, step: i32) {
        let dynamic = self.dynamic.clone();
        dynamic
            .write_field(
                self.app.world_mut(),
                self.entity,
                HEATER,
                FieldId::new(2),
                FieldValue::I32(step),
            )
            .expect("write step_mc");
    }

    fn remove_heater(&mut self) {
        let dynamic = self.dynamic.clone();
        assert!(dynamic
            .remove_component(self.app.world_mut(), self.entity, HEATER)
            .expect("remove heater"));
    }

    fn add_heater(&mut self) {
        let dynamic = self.dynamic.clone();
        assert!(dynamic
            .add_component(self.app.world_mut(), self.entity, HEATER)
            .expect("add heater"));
    }

    fn spawn_subject(&mut self) -> (Entity, StableEntityId) {
        let dynamic = self.dynamic.clone();
        dynamic
            .spawn_from_prototype(self.app.world_mut(), "lab:incubator")
            .expect("spawn extra incubator")
    }

    fn trace_point(&self) -> (u64, i32, Option<u64>, Option<String>) {
        (
            self.tick(),
            self.temperature(),
            self.due(HEAT_RULE),
            self.fault().map(ToString::to_string),
        )
    }

    fn snapshot(&self) -> GlobalSnapshot {
        capture(self.app.world()).expect("捕获当前逻辑快照")
    }

    /// 从恢复返回的 App/DynamicWorld 重建宿主；不再调用 finish。
    fn from_snapshot(
        snapshot: &GlobalSnapshot,
        simulation: CompiledSimulation,
        budget: Budget,
        stable: StableEntityId,
    ) -> Self {
        let (app, dynamic) = restore(snapshot, simulation, budget).expect("恢复逻辑快照");
        let entity = find_subject(app.world(), stable);
        Self {
            app,
            dynamic,
            entity,
            stable,
        }
    }
}

fn find_subject(world: &World, stable: StableEntityId) -> Entity {
    world
        .iter_entities()
        .find_map(|entity_ref| {
            (entity_ref.get::<StableEntityId>() == Some(&stable)).then_some(entity_ref.id())
        })
        .expect("按 StableEntityId 查找恢复后的主体")
}

fn timer_for<'a>(
    snapshot: &'a GlobalSnapshot,
    stable: StableEntityId,
    rule: &str,
) -> Option<&'a RuleTimer> {
    snapshot
        .rule_timers
        .iter()
        .find(|timer| timer.entity == stable && timer.rule == rule)
}

static TEMP_SLOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempSlotDir {
    path: PathBuf,
}

impl TempSlotDir {
    fn new() -> Self {
        let sequence = TEMP_SLOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-snapshot-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        Self { path }
    }

    fn open_store(&self) -> SnapshotSlotStore {
        SnapshotSlotStore::open(self.path.clone()).expect("打开临时快照槽位")
    }
}

impl Drop for TempSlotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_and_reopen(
    directory: &TempSlotDir,
    snapshot: &GlobalSnapshot,
    expected_generation: u64,
) -> GlobalSnapshot {
    let store = directory.open_store();
    let info = store
        .write(expected_generation, snapshot)
        .expect("写入临时快照槽位");
    assert_eq!(info.generation, expected_generation + 1);
    drop(store);

    let reopened = directory.open_store();
    let loaded = reopened
        .read_current()
        .expect("重开临时槽位")
        .expect("槽位应有当前快照");
    assert_eq!(loaded.generation, info.generation);
    assert_eq!(&loaded.snapshot, snapshot);
    loaded.snapshot
}

fn preflight_with_rule_paths(paths: &[&str]) -> Api4Preflight {
    let quoted = paths
        .iter()
        .map(|path| format!("\"{path}\""))
        .collect::<Vec<_>>()
        .join(",");
    let manifest = format!(
        r#"{{"id":"lab","version":1,"engine_api":4,"declarations":["data/components.jsonc","data/prototypes.jsonc"],"rules":[{quoted}],"views":["views/thermal.jsonc"]}}"#
    );
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", manifest),
    ])
    .expect("自定义规则清单必须预检成功")
}

fn load_incubator_with_rule_files(paths: &[&str], rules: &[DeclarationFile]) -> CompiledSimulation {
    preflight_with_rule_paths(paths)
        .compile_simulation(
            &incubator_declarations(),
            rules,
            &incubator_views(),
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("共享数据包与规则文件必须编译成功")
}

fn run_executor_trace(executor: ExecutorMode) -> Vec<(u64, i32, Option<u64>, Option<String>)> {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), executor);
    let mut trace = vec![host.trace_point()];
    for _ in 0..12 {
        host.step();
        trace.push(host.trace_point());
    }
    trace
}

const HEATER_STEP_RULE_JSON: &str = r#"{
  "schema": 2,
  "definitions": [
    {
      "id": "lab:heater_step",
      "phase": "engine:simulate",
      "priority": 0,
      "query": { "all": ["lab:heater"] },
      "when": {
        "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true }
        ]
      },
      "trigger": { "kind": "interval", "ticks": 2 },
      "actions": [
        {
          "op": "core:step_toward_i32",
          "write": "lab:heater.step_mc",
          "target": 300,
          "step": 1
        }
      ]
    }
  ],
  "overrides": []
}"#;

fn snapshot_i32(
    snapshot: &GlobalSnapshot,
    component_type: StableTypeId,
    field_id: FieldId,
) -> Option<i32> {
    snapshot
        .entities
        .iter()
        .flat_map(|entity| &entity.components)
        .find(|component| component.type_id == component_type)
        .and_then(|component| {
            component
                .fields
                .iter()
                .find(|field| field.field_id == field_id)
        })
        .and_then(|field| match field.value {
            SnapshotFieldValue::I32(value) => Some(value),
            _ => None,
        })
}

fn run_parallel_rule_trace(executor: ExecutorMode) -> Vec<GlobalSnapshot> {
    let rules = vec![
        DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES),
        DeclarationFile::new("lab", "rules/heater_step.jsonc", HEATER_STEP_RULE_JSON),
    ];
    let simulation =
        load_incubator_with_rule_files(&["rules/heat.jsonc", "rules/heater_step.jsonc"], &rules);
    let mut host = IncubatorHost::new(simulation, Budget::default(), executor);
    let mut trace = vec![host.snapshot()];
    for _ in 0..12 {
        host.step();
        assert!(
            host.fault().is_none(),
            "并行规则不得故障：{:?}",
            host.fault()
        );
        trace.push(host.snapshot());
    }
    trace
}

#[test]
fn section_5_5_runtime_steps_match_temperature_and_timer_table() {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    assert_eq!(host.tick(), 0);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.due(HEAT_RULE), None);

    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (1, 20000, Some(6))
    );

    host.steps(3);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (4, 20000, Some(6))
    );

    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (5, 20000, Some(6))
    );

    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (6, 20250, Some(11))
    );

    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (11, 20500, Some(16))
    );

    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (12, 20500, None)
    );
}

#[test]
fn pause_freezes_runtime_until_resume() {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    host.step();
    assert_eq!((host.tick(), host.due(HEAT_RULE)), (1, Some(6)));

    assert!(pause(host.app.world_mut()));
    assert!(host.status().paused());
    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (1, 20000, Some(6))
    );

    assert!(resume(host.app.world_mut()));
    assert!(!host.status().paused());
    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (6, 20250, Some(11))
    );
}

#[test]
fn removing_and_readding_heater_cancels_and_restarts_timer() {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    host.steps(4);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (4, 20000, Some(6))
    );

    host.remove_heater();
    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (5, 20000, None)
    );
    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (6, 20000, None)
    );

    host.add_heater();
    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (7, 20000, Some(12))
    );
    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (12, 20250, Some(17))
    );
}

#[test]
fn step_300_still_clamps_exactly_to_target() {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    host.write_step(300);
    host.step();
    assert_eq!((host.tick(), host.due(HEAT_RULE)), (1, Some(6)));
    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (6, 20300, Some(11))
    );
    host.steps(5);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (11, 20500, Some(16))
    );
}

#[test]
fn two_subject_budget_exceeded_writes_nothing_and_freezes() {
    let budget = Budget {
        max_subjects: 1,
        ..Budget::default()
    };
    let mut host = IncubatorHost::new(load_incubator(), budget, ExecutorMode::Single);
    let (second_entity, second_stable) = host.spawn_subject();
    host.step();
    let expected = RuntimeFault::BudgetExceeded {
        stage: RuntimeStage::Observe,
        resource: "subjects",
        limit: 1,
        actual: 2,
    };
    assert_eq!(host.fault(), Some(&expected));
    assert_eq!(host.tick(), 0);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.temperature_of(second_entity), 20000);
    assert_eq!(host.due(HEAT_RULE), None);
    assert_eq!(host.status().due(second_stable.0, HEAT_RULE), None);

    host.step();
    assert_eq!(host.fault(), Some(&expected));
    assert_eq!(host.tick(), 0);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.temperature_of(second_entity), 20000);
}

#[test]
fn two_rules_writing_same_field_conflict_leaves_tick_and_timers_unchanged() {
    let second_rule = DeclarationFile::new(
        "lab",
        "rules/heat_b.jsonc",
        LAB_RULES
            .replace("\"lab:heat\"", "\"lab:heat_b\"")
            .replace("\"priority\": 0", "\"priority\": 1"),
    );
    let mut rules = incubator_rules();
    rules.push(second_rule);
    let simulation =
        load_incubator_with_rule_files(&["rules/heat.jsonc", "rules/heat_b.jsonc"], &rules);
    let mut host = IncubatorHost::new(simulation, Budget::default(), ExecutorMode::Single);
    host.steps(5);
    assert_eq!(host.tick(), 5);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.due(HEAT_RULE), Some(6));
    assert_eq!(host.due(HEAT_RULE_B), Some(6));

    host.step();
    let expected = RuntimeFault::DuplicateWrite {
        stable_id: host.stable.0,
        component_id: THERMAL,
        field_id: FieldId::new(1),
    };
    assert_eq!(host.fault(), Some(&expected));
    assert_eq!(host.tick(), 5);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.due(HEAT_RULE), Some(6));
    assert_eq!(host.due(HEAT_RULE_B), Some(6));

    host.step();
    assert_eq!(host.fault(), Some(&expected));
    assert_eq!(host.tick(), 5);
    assert_eq!(host.temperature(), 20000);
    assert_eq!(host.due(HEAT_RULE), Some(6));
    assert_eq!(host.due(HEAT_RULE_B), Some(6));
}

#[test]
fn duplicate_install_has_no_side_effects_and_binding_is_world_bound() {
    let mut host = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (1, 20000, Some(6))
    );

    let error = install(&mut host.app, load_incubator(), Budget::default())
        .err()
        .expect("重复安装必须失败");
    assert_eq!(error, InstallError::AlreadyInstalled);
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (1, 20000, Some(6))
    );

    host.step();
    assert_eq!(
        (host.tick(), host.temperature(), host.due(HEAT_RULE)),
        (2, 20000, Some(6))
    );

    let mut other = IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    let error = host
        .dynamic
        .spawn_from_prototype(other.app.world_mut(), "lab:incubator")
        .unwrap_err();
    assert_eq!(error, DynamicError::CrossWorld);
}

#[test]
fn single_thread_and_multi_thread_executor_traces_match() {
    let single = run_executor_trace(ExecutorMode::Single);
    let multi = run_executor_trace(ExecutorMode::Multi);
    assert_eq!(single.len(), 13);
    assert_eq!(single, multi);
}

#[test]
fn two_parallel_rule_batches_match_across_executors_step_by_step() {
    let single = run_parallel_rule_trace(ExecutorMode::Single);
    let multi = run_parallel_rule_trace(ExecutorMode::Multi);
    assert_eq!(single.len(), 13);
    assert_eq!(single, multi);

    let final_snapshot = &single[12];
    assert_eq!(
        snapshot_i32(final_snapshot, THERMAL, FieldId::new(1)),
        Some(20500)
    );
    assert_eq!(
        snapshot_i32(final_snapshot, HEATER, FieldId::new(2)),
        Some(255)
    );
    assert!(single.iter().any(|snapshot| {
        snapshot
            .rule_timers
            .iter()
            .any(|timer| timer.rule == HEAT_RULE)
            && snapshot
                .rule_timers
                .iter()
                .any(|timer| timer.rule == HEATER_STEP_RULE)
    }));
}

#[test]
fn snapshot_step_4_restores_from_disk_and_matches_uninterrupted_through_12() {
    let temp = TempSlotDir::new();
    let compiled = load_incubator();
    let identity = compiled.simulation_identity_bytes();
    let mut reference = IncubatorHost::new_with_perturbed_registration(
        compiled,
        Budget::default(),
        ExecutorMode::Single,
    );
    reference.steps(4);

    let saved = reference.snapshot();
    assert_eq!(saved.tick, 4);
    assert_eq!(saved.definition, identity);
    let timer = timer_for(&saved, reference.stable, HEAT_RULE).expect("第4步应保留规则计时");
    assert_eq!(timer.remaining_ticks, 2);
    assert_eq!(saved.rule_timers.len(), 1);

    let on_disk = write_and_reopen(&temp, &saved, 0);
    assert_eq!(on_disk, saved);
    let mut restored = IncubatorHost::from_snapshot(
        &on_disk,
        load_incubator(),
        Budget::default(),
        reference.stable,
    );
    assert_eq!(
        (
            restored.tick(),
            restored.temperature(),
            restored.due(HEAT_RULE)
        ),
        (4, 20000, Some(6))
    );
    assert_eq!(restored.snapshot(), saved);

    for step in 5..=12 {
        reference.step();
        restored.step();
        assert_eq!(restored.tick(), step);
        assert_eq!(
            restored.snapshot(),
            reference.snapshot(),
            "第 {step} 步完整快照"
        );
        assert_eq!(
            (restored.temperature(), restored.due(HEAT_RULE)),
            (reference.temperature(), reference.due(HEAT_RULE)),
            "第 {step} 步温度/计时"
        );
    }
}

#[test]
fn snapshot_step_11_keeps_timer_to_16_and_step_12_clears_it() {
    let temp = TempSlotDir::new();
    let mut reference =
        IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    reference.steps(11);

    let saved = reference.snapshot();
    assert_eq!(saved.tick, 11);
    let timer = timer_for(&saved, reference.stable, HEAT_RULE).expect("第11步应保留规则计时");
    assert_eq!(timer.remaining_ticks, 5);

    let on_disk = write_and_reopen(&temp, &saved, 0);
    let mut restored = IncubatorHost::from_snapshot(
        &on_disk,
        load_incubator(),
        Budget::default(),
        reference.stable,
    );
    assert_eq!(
        (restored.temperature(), restored.due(HEAT_RULE)),
        (20500, Some(16))
    );

    restored.step();
    reference.step();
    assert_eq!(restored.tick(), 12);
    assert_eq!(restored.temperature(), 20500);
    assert_eq!(restored.due(HEAT_RULE), None);
    let cleared = restored.snapshot();
    assert!(timer_for(&cleared, restored.stable, HEAT_RULE).is_none());
    assert_eq!(cleared, reference.snapshot());
}

#[test]
fn snapshot_rejections_preserve_world_and_original_slot() {
    let temp = TempSlotDir::new();
    let mut original =
        IncubatorHost::new(load_incubator(), Budget::default(), ExecutorMode::Single);
    original.steps(4);
    let good = original.snapshot();
    let persisted = write_and_reopen(&temp, &good, 0);
    let before = temp
        .open_store()
        .read_current()
        .expect("读取原档")
        .expect("原档存在");
    assert_eq!(before.snapshot, persisted);
    assert_eq!(
        timer_for(&before.snapshot, original.stable, HEAT_RULE)
            .expect("原档计时")
            .remaining_ticks,
        2
    );

    let mut bad_definition = persisted.clone();
    bad_definition.definition.push(0xFF);
    assert!(restore(&bad_definition, load_incubator(), Budget::default()).is_err());

    let mut bad_rule_timer = persisted.clone();
    bad_rule_timer.rule_timers[0].rule = "lab:missing".to_string();
    assert!(restore(&bad_rule_timer, load_incubator(), Budget::default()).is_err());

    let mut over_interval = persisted.clone();
    over_interval.rule_timers[0].remaining_ticks = 6;
    assert!(restore(&over_interval, load_incubator(), Budget::default()).is_err());

    assert_eq!(
        (
            original.tick(),
            original.temperature(),
            original.due(HEAT_RULE)
        ),
        (4, 20000, Some(6))
    );
    let unchanged = temp
        .open_store()
        .read_current()
        .expect("重开原档")
        .expect("原档存在");
    assert_eq!(unchanged.generation, before.generation);
    assert_eq!(unchanged.snapshot, before.snapshot);

    let budget = Budget {
        max_subjects: 1,
        ..Budget::default()
    };
    let mut faulted = IncubatorHost::new(load_incubator(), budget, ExecutorMode::Single);
    let _ = faulted.spawn_subject();
    faulted.step();
    let fault_before = faulted.fault().cloned();
    assert!(fault_before.is_some());
    assert_eq!((faulted.tick(), faulted.temperature()), (0, 20000));
    assert!(capture(faulted.app.world()).is_err());
    assert_eq!(faulted.fault().cloned(), fault_before);
    assert_eq!((faulted.tick(), faulted.temperature()), (0, 20000));

    let after_failed_capture = temp
        .open_store()
        .read_current()
        .expect("读取原档")
        .expect("原档存在");
    assert_eq!(after_failed_capture.generation, before.generation);
    assert_eq!(after_failed_capture.snapshot, before.snapshot);

    original.step();
    assert_eq!(
        (
            original.tick(),
            original.temperature(),
            original.due(HEAT_RULE)
        ),
        (5, 20000, Some(6))
    );
}

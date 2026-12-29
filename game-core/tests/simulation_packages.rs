//! M9 生产内嵌包与普通包目录装配验收。
//!
//! 覆盖可信内嵌 `engine` 身份包 / `core` 生存包经 `PackageSet` 装配、旧规则转换
//! 共存、与原生生存共用同一真实 World 的固定步与保存恢复、温控视图校验，以及
//! 普通包冒充 `core` / `engine` 和越权调用保留宿主请求的拒绝。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    privacy::ExactHealth,
    rules::{DamageEvent, Deaths, EventDeath, Hunger, PreparedRules, RuleTick},
    simulation_rules::{
        checkpoint,
        packages::{load_survival_packages, SurvivalPackagesError, EMBEDDED_ENGINE_SOURCE},
        CompiledSurvivalHost, DEATH_RULE_ID, GAMEPLAY_DAMAGE_OP, GAMEPLAY_DEATH_OP,
        HEALTH_COMPONENT, HOST_REQUEST_VERSION, HUNGER_COMPONENT, STARVATION_RULE_ID,
    },
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    definition::rules::HostRequestArgument,
    definition::{
        views, ActionPlan, Audience, FieldId, FieldValue, RulePhase, StableTypeId, ENGINE_IDENTITY,
        STABLE_ENTITY_ID_BINDING,
    },
    dynamic::{DynamicValue, DynamicWorld},
    identity::StableEntityId,
    modding::PackageSourceError,
    simulation::{state as sim_state, Budget, SimulationState},
    snapshot::GlobalSnapshot,
};

const SURVIVOR_ID: u64 = 42;
const THERMAL_TYPE: StableTypeId = StableTypeId::new(7001);
const THERMAL_CURRENT: FieldId = FieldId::new(1);
const THERMAL_TARGET: FieldId = FieldId::new(2);

fn thermal_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../game-engine/tests/fixtures/incubator/lab")
}

fn app_for_host(host: CompiledSurvivalHost) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app
}

fn spawn_survivor(app: &mut App, stable_id: u64, health: i32, hunger: i32) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(stable_id),
        ExactHealth::full(health),
        Hunger::new(hunger, 10).unwrap(),
    ));
    entity
}

fn find_stable(world: &World, stable: u64) -> Option<Entity> {
    world.iter_entities().find_map(|entity_ref| {
        entity_ref
            .get::<StableEntityId>()
            .is_some_and(|id| id.0 == stable)
            .then_some(entity_ref.id())
    })
}

fn stable_id_of(world: &World, entity: Entity) -> u64 {
    world.get::<StableEntityId>(entity).map_or(0, |id| id.0)
}

fn step_checked(app: &mut App, expected_tick: u64) {
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), expected_tick);
    assert!(
        state.fault().is_none(),
        "tick {expected_tick} faulted: {:?}",
        state.fault()
    );
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Trace {
    damage: Vec<(u64, u64, i32)>,
    death: Vec<(u64, u64)>,
    actor_die: Vec<(u64, u64)>,
    present: Vec<(u64, u64, bool)>,
    health: Vec<(u64, u64, i32)>,
    hunger: Vec<(u64, u64, i32)>,
    thermal_current: Vec<(u64, u64, i32)>,
    thermal_target: Vec<(u64, u64, i32)>,
}

fn read_thermal(
    dynamic: &DynamicWorld,
    world: &World,
    entity: Entity,
    field: FieldId,
    tick: u64,
) -> i32 {
    match dynamic.read_field(world, entity, THERMAL_TYPE, field) {
        Ok(DynamicValue::I32(value)) => value,
        other => panic!("tick {tick} 温控字段 {field:?} 读取失败：{other:?}"),
    }
}

fn record_tick(
    app: &mut App,
    tick: u64,
    survivor: u64,
    survivor_before_step: Option<Entity>,
    incubator: u64,
    dynamic: &DynamicWorld,
    trace: &mut Trace,
) {
    let damage: Vec<DamageEvent> = app
        .world_mut()
        .resource_mut::<Messages<DamageEvent>>()
        .drain()
        .collect();
    let deaths: Vec<EventDeath> = app
        .world_mut()
        .resource_mut::<Messages<EventDeath>>()
        .drain()
        .collect();
    let actor_messages: Vec<ActorMessage> = app
        .world_mut()
        .resource_mut::<Messages<ActorMessage>>()
        .drain()
        .collect();
    let world = app.world();
    for event in damage {
        trace
            .damage
            .push((tick, stable_id_of(world, event.entity), event.amount));
    }
    for event in deaths {
        trace.death.push((tick, stable_id_of(world, event.entity)));
    }
    for message in actor_messages {
        if matches!(message.event, ActorEvent::Die) {
            let target = if Some(message.target) == survivor_before_step {
                survivor
            } else {
                stable_id_of(world, message.target)
            };
            trace.actor_die.push((tick, target));
        }
    }
    let survivor_entity = find_stable(world, survivor);
    let incubator_entity = find_stable(world, incubator);
    trace
        .present
        .push((tick, survivor, survivor_entity.is_some()));
    trace
        .present
        .push((tick, incubator, incubator_entity.is_some()));
    if let Some(entity) = survivor_entity {
        if let Some(health) = world.get::<ExactHealth>(entity) {
            trace.health.push((tick, survivor, health.current));
        }
        if let Some(hunger) = world.get::<Hunger>(entity) {
            trace.hunger.push((tick, survivor, hunger.current()));
        }
    }
    if let Some(entity) = incubator_entity {
        trace.thermal_current.push((
            tick,
            incubator,
            read_thermal(dynamic, world, entity, THERMAL_CURRENT, tick),
        ));
        trace.thermal_target.push((
            tick,
            incubator,
            read_thermal(dynamic, world, entity, THERMAL_TARGET, tick),
        ));
    }
}

#[test]
fn packages_load_trusted_embedded_engine_core_and_ordinary_thermal_fixture() {
    let set = load_survival_packages(&[thermal_fixture()]).unwrap();
    assert!(set.preflight().trusted_engine_present());
    assert!(set.preflight().trusted_core_present());
    assert_eq!(set.source_of("engine"), Some(EMBEDDED_ENGINE_SOURCE));
    assert!(set.preflight().manifest("engine").unwrap().trusted_engine);
    assert!(set.preflight().manifest("core").unwrap().trusted_core);
    let lab = set.preflight().manifest("lab").unwrap();
    assert!(!lab.trusted_engine);
    assert!(!lab.trusted_core);
    assert_eq!(
        set.preflight().manifest("engine").unwrap().declarations,
        ["data/identity.jsonc"]
    );
    assert_eq!(
        set.preflight().manifest("core").unwrap().declarations,
        ["data/survival.jsonc"]
    );
    assert_eq!(
        set.preflight().manifest("core").unwrap().rules,
        ["rules/survival.jsonc"]
    );

    let host =
        CompiledSurvivalHost::from_packages(&[thermal_fixture()], Budget::default()).unwrap();
    assert_eq!(host.budget(), Budget::default());
    let definition = host.simulation().definition();
    let identity = definition.component(ENGINE_IDENTITY).unwrap();
    assert_eq!(
        identity
            .binding
            .as_ref()
            .map(|binding| binding.name.as_str()),
        Some(STABLE_ENTITY_ID_BINDING)
    );
    assert!(definition.component(HEALTH_COMPONENT).is_some());
    assert!(definition.component(HUNGER_COMPONENT).is_some());
    assert!(definition.component("lab:thermal").is_some());
    assert!(definition.component("lab:heater").is_some());
    assert!(definition.prototype("lab:incubator").is_some());
    assert!(host
        .simulation()
        .native_registry()
        .spec_by_binding(HEALTH_COMPONENT)
        .is_some());
    assert!(host
        .simulation()
        .native_registry()
        .spec_by_binding(HUNGER_COMPONENT)
        .is_some());

    let rules = host.simulation().rules();
    assert_eq!(
        rules.rule(STARVATION_RULE_ID).unwrap().actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DAMAGE_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: STARVATION_RULE_ID.into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::PositiveI32(1),
        }]
    );
    assert_eq!(
        rules.rule(DEATH_RULE_ID).unwrap().actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DEATH_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: DEATH_RULE_ID.into(),
            phase: RulePhase::EngineReaction,
            argument: HostRequestArgument::None,
        }]
    );
    assert!(rules.rule("lab:heat").is_some());
    assert!(host.simulation().views().view("lab:thermal").is_some());
}

#[test]
fn converted_prepared_rules_coexist_with_package_assembly_and_keep_identity() {
    let packages = CompiledSurvivalHost::from_packages(&[], Budget::default()).unwrap();
    let prepared = PreparedRules::builtin(true).unwrap();
    let converted =
        CompiledSurvivalHost::from_packages_with_prepared(&prepared, &[], Budget::default())
            .unwrap();
    assert_eq!(
        converted.simulation().simulation_identity_bytes(),
        packages.simulation().simulation_identity_bytes(),
        "转换后的最终规则与内嵌规则应冻结为同一包装配身份"
    );
    assert_eq!(
        converted.simulation().definition(),
        packages.simulation().definition()
    );
    assert_eq!(
        converted.simulation().rules().rules().collect::<Vec<_>>(),
        packages.simulation().rules().rules().collect::<Vec<_>>()
    );

    let with_thermal = CompiledSurvivalHost::from_packages_with_prepared(
        &prepared,
        &[thermal_fixture()],
        Budget::default(),
    )
    .unwrap();
    assert!(with_thermal
        .simulation()
        .definition()
        .component("lab:thermal")
        .is_some());
    assert!(with_thermal.simulation().rules().rule("lab:heat").is_some());
    assert!(with_thermal
        .simulation()
        .views()
        .view("lab:thermal")
        .is_some());

    let legacy = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap();
    assert_eq!(
        legacy.simulation().rules().rules().collect::<Vec<_>>(),
        converted.simulation().rules().rules().collect::<Vec<_>>(),
        "原有 from_prepared 转换入口应继续共存且规则计划一致"
    );
}

#[test]
fn thermal_package_and_native_survival_run_fixed_steps_and_restore_in_same_world() {
    let host =
        CompiledSurvivalHost::from_packages(&[thermal_fixture()], Budget::default()).unwrap();
    let candidate_host = host.clone();
    let definition = host.simulation().definition().clone();
    let mut live = app_for_host(host);
    assert!(live.world().get_resource::<RuleTick>().is_none());
    assert!(live.world().get_resource::<SimulationState>().is_some());

    let dynamic = DynamicWorld::bind(live.world_mut(), &definition).unwrap();
    let survivor_entity = spawn_survivor(&mut live, SURVIVOR_ID, 1, 0);
    let (incubator_entity, incubator_id) = dynamic
        .spawn_from_prototype(live.world_mut(), "lab:incubator")
        .unwrap();
    assert_eq!(stable_id_of(live.world(), survivor_entity), SURVIVOR_ID);
    assert_eq!(incubator_id, StableEntityId(43));
    let incubator = incubator_id.0;
    assert_eq!(stable_id_of(live.world(), incubator_entity), incubator);

    let mut ignored = Trace::default();
    for tick in 1..=10 {
        let live_survivor = find_stable(live.world(), SURVIVOR_ID);
        step_checked(&mut live, tick);
        record_tick(
            &mut live,
            tick,
            SURVIVOR_ID,
            live_survivor,
            incubator,
            &dynamic,
            &mut ignored,
        );
    }
    let state = sim_state(live.world()).unwrap();
    assert_eq!(state.due(SURVIVOR_ID, STARVATION_RULE_ID), Some(61));
    assert_eq!(state.due(incubator, "lab:heat"), Some(11));
    assert_eq!(
        live.world()
            .get::<ExactHealth>(survivor_entity)
            .unwrap()
            .current,
        1
    );
    assert_eq!(
        read_thermal(
            &dynamic,
            live.world(),
            incubator_entity,
            THERMAL_CURRENT,
            10
        ),
        20_250
    );

    let snapshot = checkpoint::capture(live.world_mut()).unwrap();
    let bytes = snapshot.encode().unwrap();
    let decoded = GlobalSnapshot::decode(&bytes).unwrap();
    let candidate = app_for_host(candidate_host);
    let (mut restored, restored_dynamic) = checkpoint::restore(&decoded, candidate).unwrap();
    assert_eq!(sim_state(restored.world()).unwrap().tick(), 10);
    let restored_state = sim_state(restored.world()).unwrap();
    assert_eq!(
        restored_state.due(SURVIVOR_ID, STARVATION_RULE_ID),
        Some(61)
    );
    assert_eq!(restored_state.due(incubator, "lab:heat"), Some(11));
    let restored_survivor = find_stable(restored.world(), SURVIVOR_ID).unwrap();
    assert_eq!(
        restored.world().get::<ExactHealth>(restored_survivor),
        Some(&ExactHealth { current: 1, max: 1 })
    );
    assert_eq!(
        restored
            .world()
            .get::<Hunger>(restored_survivor)
            .map(Hunger::current),
        Some(0)
    );
    let restored_incubator = find_stable(restored.world(), incubator).unwrap();
    assert_eq!(
        read_thermal(
            &restored_dynamic,
            restored.world(),
            restored_incubator,
            THERMAL_CURRENT,
            10
        ),
        20_250
    );

    let mut live_trace = Trace::default();
    let mut restored_trace = Trace::default();
    for tick in 11..=65 {
        let live_survivor = find_stable(live.world(), SURVIVOR_ID);
        step_checked(&mut live, tick);
        record_tick(
            &mut live,
            tick,
            SURVIVOR_ID,
            live_survivor,
            incubator,
            &dynamic,
            &mut live_trace,
        );
        let restored_survivor = find_stable(restored.world(), SURVIVOR_ID);
        step_checked(&mut restored, tick);
        record_tick(
            &mut restored,
            tick,
            SURVIVOR_ID,
            restored_survivor,
            incubator,
            &restored_dynamic,
            &mut restored_trace,
        );
    }
    assert_eq!(restored_trace, live_trace, "恢复后应与未中断世界逐步一致");
    assert_eq!(live_trace.damage, vec![(61, SURVIVOR_ID, 1)]);
    assert_eq!(live_trace.death, vec![(61, SURVIVOR_ID)]);
    assert_eq!(live_trace.actor_die, vec![(62, SURVIVOR_ID)]);
    assert_eq!(
        live_trace
            .present
            .iter()
            .find(|&&(_, id, present)| id == SURVIVOR_ID && !present)
            .map(|&(tick, _, _)| tick),
        Some(62),
        "第 62 步清理移除主体"
    );
    assert_eq!(
        live_trace
            .health
            .iter()
            .find(|&&(tick, id, _)| tick == 61 && id == SURVIVOR_ID)
            .map(|&(_, _, value)| value),
        Some(0)
    );
    assert_eq!(
        live_trace
            .thermal_current
            .iter()
            .find(|&&(tick, id, _)| tick == 11 && id == incubator)
            .map(|&(_, _, value)| value),
        Some(20_500)
    );
    for app in [&live, &restored] {
        assert_eq!(app.world().resource::<Deaths>().count, 1);
        assert!(find_stable(app.world(), SURVIVOR_ID).is_none());
        assert!(find_stable(app.world(), incubator).is_some());
        let state = sim_state(app.world()).unwrap();
        assert_eq!(state.tick(), 65);
        assert!(state.fault().is_none());
    }
}

#[test]
fn packaged_views_validate_audience_and_presentation_projection() {
    let host =
        CompiledSurvivalHost::from_packages(&[thermal_fixture()], Budget::default()).unwrap();
    let view = host.simulation().views().view("lab:thermal").unwrap();
    let replication = view.replication.as_ref().unwrap();
    assert_eq!(replication.fields.len(), 2);
    assert_eq!(replication.fields[0].name, "current_mc");
    assert_eq!(replication.fields[0].audience, Audience::Subscribers);
    assert_eq!(replication.fields[1].name, "target_mc");
    assert_eq!(replication.fields[1].audience, Audience::Owner);

    let presentation = view.presentation.as_ref().unwrap();
    assert_eq!(presentation.fields.len(), 2);
    let temperature = &presentation.fields[0];
    assert_eq!(temperature.alias, "temperature_c");
    assert_eq!(temperature.audience, Audience::Subscribers);
    assert_eq!(
        temperature.display_value(FieldValue::I32(20_250)),
        Some(20.25)
    );
    let setpoint = &presentation.fields[1];
    assert_eq!(setpoint.alias, "setpoint_c");
    assert_eq!(setpoint.audience, Audience::Owner);
    let setpoint_c = setpoint.display_value(FieldValue::I32(20_500)).unwrap();
    assert!((setpoint_c - 20.5).abs() < 1e-6, "{setpoint_c}");

    let subscriber = views::visible_view(view, true, false).unwrap();
    assert_eq!(subscriber.replication.len(), 1);
    assert_eq!(subscriber.replication[0].name, "current_mc");
    assert_eq!(subscriber.presentation.len(), 1);
    assert_eq!(subscriber.presentation[0].alias, "temperature_c");

    let owner = views::visible_view(view, true, true).unwrap();
    assert_eq!(owner.replication.len(), 2);
    assert_eq!(owner.presentation.len(), 2);
    assert_eq!(
        views::visible_view(view, false, true).unwrap_err(),
        views::ViewAccessError::NotSubscribed
    );
    assert!(!views::field_visible(Audience::ServerOnly, true, true));
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempPackage {
    path: PathBuf,
}

impl TempPackage {
    fn new(label: &str) -> Self {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-simulation-packages-{}-{label}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("创建临时包目录");
        Self { path }
    }

    fn write(&self, relative: &str, source: &str) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建临时包子目录");
        }
        fs::write(path, source).expect("写入临时包文件");
    }

    fn path(&self) -> PathBuf {
        self.path.clone()
    }
}

impl Drop for TempPackage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn source_error(error: SurvivalPackagesError) -> PackageSourceError {
    match error {
        SurvivalPackagesError::Source(source) => source,
        other => panic!("期望包来源错误，实际为 {other:?}"),
    }
}

fn rogue_package(label: &str, rule_id: &str, action: &str) -> TempPackage {
    let package = TempPackage::new(label);
    package.write(
        "mod.json",
        r#"{"id":"rogue","version":1,"engine_api":4,"load_after":["core"],"rules":["rules/steal.jsonc"]}"#,
    );
    let rules = format!(
        r#"{{
          "schema": 2,
          "definitions": [{{
            "id": "{rule_id}",
            "phase": "engine:simulate",
            "priority": 0,
            "query": {{ "all": ["core:health"] }},
            "when": {{
              "all": [{{
                "op": "core:lte",
                "left": {{ "field": "core:health.current" }},
                "right": 0
              }}]
            }},
            "trigger": {{ "kind": "interval", "ticks": 1 }},
            "actions": [{action}]
          }}],
          "overrides": []
        }}"#
    );
    package.write("rules/steal.jsonc", &rules);
    package
}

#[test]
fn ordinary_packages_cannot_impersonate_core_or_engine_namespaces() {
    let core = TempPackage::new("forged-core");
    core.write(
        "mod.json",
        r#"{"id":"core","version":1,"engine_api":4,"declarations":["data/survival.jsonc"],"rules":["rules/survival.jsonc"]}"#,
    );
    core.write("data/survival.jsonc", r#"{"components":[]}"#);
    core.write(
        "rules/survival.jsonc",
        r#"{"schema":2,"definitions":[],"overrides":[]}"#,
    );
    let error = CompiledSurvivalHost::from_packages(&[core.path()], Budget::default()).unwrap_err();
    match source_error(error) {
        PackageSourceError::Preflight(error) => {
            assert_eq!(error.package, "core");
            assert_eq!(error.field, "id");
            assert!(error.message.contains("宿主"), "{error}");
        }
        other => panic!("普通目录冒充 core 应在预检拒绝，实际为 {other:?}"),
    }

    let engine = TempPackage::new("forged-engine");
    engine.write(
        "mod.json",
        r#"{"id":"engine","version":1,"engine_api":4,"declarations":["data/identity.jsonc"]}"#,
    );
    engine.write(
        "data/identity.jsonc",
        r#"{"components":[{"id":"engine:identity","bind":"engine:stable_entity_id","expose":["value"],"access":"read_only"}]}"#,
    );
    let error =
        CompiledSurvivalHost::from_packages(&[engine.path()], Budget::default()).unwrap_err();
    match source_error(error) {
        PackageSourceError::Preflight(error) => {
            assert_eq!(error.package, "engine");
            assert_eq!(error.field, "id");
            assert!(error.message.contains("宿主"), "{error}");
        }
        other => panic!("普通目录冒充 engine 应在预检拒绝，实际为 {other:?}"),
    }

    let forged_rule = rogue_package(
        "forged-core-rule",
        "core:starvation",
        r#"{"op":"gameplay:damage","amount":1}"#,
    );
    let error =
        CompiledSurvivalHost::from_packages(&[forged_rule.path()], Budget::default()).unwrap_err();
    match source_error(error) {
        PackageSourceError::Compile(error) => {
            assert_eq!(error.package, "rogue");
            assert_eq!(error.field, "definitions[0].id");
            assert!(error.message.contains("不属于声明包"), "{error}");
        }
        other => panic!("普通包规则冒充 core 应被拒绝，实际为 {other:?}"),
    }

    let forged_declaration = TempPackage::new("forged-core-decl");
    forged_declaration.write(
        "mod.json",
        r#"{"id":"rogue","version":1,"engine_api":4,"declarations":["data/fake.jsonc"]}"#,
    );
    forged_declaration.write(
        "data/fake.jsonc",
        r#"{"components":[{"id":"core:health","bind":"core:health","expose":["current"],"access":"read_only"}]}"#,
    );
    let error =
        CompiledSurvivalHost::from_packages(&[forged_declaration.path()], Budget::default())
            .unwrap_err();
    match source_error(error) {
        PackageSourceError::Compile(error) => {
            assert_eq!(error.package, "rogue");
            assert_eq!(error.field, "components[0].id");
            assert!(error.message.contains("不属于声明包"), "{error}");
        }
        other => panic!("普通包声明冒充 core 应被拒绝，实际为 {other:?}"),
    }
}

#[test]
fn ordinary_packages_cannot_call_reserved_host_requests() {
    for (label, action, expected_op) in [
        (
            "rogue-damage",
            r#"{"op":"gameplay:damage","amount":1}"#,
            GAMEPLAY_DAMAGE_OP,
        ),
        (
            "rogue-death",
            r#"{"op":"gameplay:request_death"}"#,
            GAMEPLAY_DEATH_OP,
        ),
    ] {
        let package = rogue_package(label, "rogue:steal", action);
        let error =
            CompiledSurvivalHost::from_packages(&[package.path()], Budget::default()).unwrap_err();
        match source_error(error) {
            PackageSourceError::Compile(error) => {
                assert_eq!(error.package, "rogue");
                assert_eq!(error.file, "rules/steal.jsonc");
                assert_eq!(error.field, "definitions[0].actions[0].op");
                assert!(
                    error.message.contains("未授权给规则 rogue:steal"),
                    "{expected_op}: {error}"
                );
            }
            other => panic!("普通包越权调用 {expected_op} 应被拒绝，实际为 {other:?}"),
        }
    }
}

fn leak_package(label: &str, when: &str, target: &str) -> TempPackage {
    let package = TempPackage::new(label);
    package.write(
        "mod.json",
        r#"{"id":"rogue","version":1,"engine_api":4,"load_after":["core"],"declarations":["data/components.jsonc"],"rules":["rules/leak.jsonc"]}"#,
    );
    package.write(
        "data/components.jsonc",
        r#"{"components":[{"id":"rogue:leak","type_id":7301,"version":1,"persist":false,"fields":{"published":{"id":1,"type":"i32","default":0,"audience":"subscribers"}}}]}"#,
    );
    let rules = format!(
        r#"{{
          "schema": 2,
          "definitions": [{{
            "id": "rogue:leak",
            "phase": "engine:simulate",
            "priority": 0,
            "query": {{ "all": ["core:health", "rogue:leak"] }},
            "when": {{
              "all": [{when}]
            }},
            "trigger": {{ "kind": "interval", "ticks": 1 }},
            "actions": [{{
              "op": "core:step_toward_i32",
              "write": "rogue:leak.published",
              "target": {target},
              "step": 1
            }}]
          }}],
          "overrides": []
        }}"#
    );
    package.write("rules/leak.jsonc", &rules);
    package
}

#[test]
fn ordinary_packages_cannot_forward_core_private_fields_into_public_fields() {
    for (label, when, target, expected_field) in [
        (
            "leak-condition",
            r#"{"op":"core:lte","left":{"field":"core:health.current"},"right":0}"#,
            "0",
            "definitions[0].when.all[0].left.field",
        ),
        (
            "leak-target",
            r#"{"op":"core:eq","left":{"field":"rogue:leak.published"},"right":0}"#,
            r#"{"field":"core:health.current"}"#,
            "definitions[0].actions[0].target.field",
        ),
    ] {
        let package = leak_package(label, when, target);
        let error =
            CompiledSurvivalHost::from_packages(&[package.path()], Budget::default()).unwrap_err();
        match source_error(error) {
            PackageSourceError::Compile(error) => {
                assert_eq!(error.package, "rogue");
                assert_eq!(error.file, "rules/leak.jsonc");
                assert_eq!(error.field, expected_field);
                assert!(
                    error.message.contains("其他包受限字段")
                        && error.message.contains("server_only"),
                    "{label}: {error}"
                );
            }
            other => panic!("普通包绕过私有字段 {label} 应被拒绝，实际为 {other:?}"),
        }
    }
}

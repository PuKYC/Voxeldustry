//! 真实 `CoreGameBuilder` 入口的编译生存宿主验收。
//!
//! 覆盖显式 opt-in 安装、无体素 profile 的真实 `FixedUpdate` 轨迹、旧执行器/写盘
//! 会话缺席，以及副本/只读/预装冲突在修改 `App` 前拒绝。

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use bevy::prelude::*;
use game_core::{
    app::{CoreGameBuilder, GameDefinition},
    input::{control::InputSourceId, raw::RawInputFrame, staging::InputStaging},
    privacy::ExactHealth,
    rules::{
        DamageEvent, Deaths, EventDeath, Hunger, PreparedRules, RuleFault, RuleSaveSession,
        RuleTick, SimulationRole, SurvivalDefaults,
    },
    simulation_rules::{CompiledSurvivalHost, DEATH_RULE_ID, STARVATION_RULE_ID},
    world::{streaming::SaveBlocked, ActivePlugins, ModuleRole, ReadOnlySession},
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    definition::{FieldId, StableTypeId},
    dynamic::{DynamicValue, DynamicWorld},
    identity::StableEntityId,
    simulation::{self, state as sim_state, Budget, SimulationState},
};

const LAB_THERMAL: StableTypeId = StableTypeId::new(7001);
const LAB_CURRENT: FieldId = FieldId::new(1);

fn lab_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../game-engine/tests/fixtures/incubator/lab")
}

fn base_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app
}

fn prepared_authority() -> game_core::app::PreparedGame {
    CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .expect("真实无体素 gameplay+death+stable_id profile 应准备成功")
}

fn assert_no_new_install_state(app: &App) {
    let world = app.world();
    assert!(world.get_resource::<GameDefinition>().is_none());
    assert!(world.get_resource::<PreparedRules>().is_none());
    assert!(world.get_resource::<ActorRuntime>().is_none());
    assert!(world.get_resource::<SimulationState>().is_none());
    assert!(world.get_resource::<SurvivalDefaults>().is_none());
    assert!(world.get_resource::<ActivePlugins>().is_none());
    assert!(world.get_resource::<Deaths>().is_none());
    assert!(world.get_resource::<RuleTick>().is_none());
    assert!(!app.is_plugin_added::<game_engine::sim::EngineSetPlugin>());
    assert!(!app.is_plugin_added::<game_engine::identity::StableIdPlugin>());
}

#[test]
fn real_builder_profile_installs_compiled_host_and_runs_fixed_tick_trajectory() {
    let mut app = base_app();
    prepared_authority()
        .install_compiled_survival(&mut app)
        .expect("显式 opt-in 编译生存装配应成功");

    let world = app.world();
    let active = world.resource::<ActivePlugins>().ids();
    assert!(active.contains(&"gameplay"), "{active:?}");
    assert!(active.contains(&"death"), "{active:?}");
    assert!(active.contains(&"stable_id"), "{active:?}");
    assert!(!active.contains(&"world"), "{active:?}");
    assert!(!active.contains(&"streaming"), "{active:?}");
    assert!(!active.contains(&"terrain"), "{active:?}");

    // 新版宿主已选择；旧规则执行器、旧规则定义资源、旧故障/时钟与旧写盘会话均未安装。
    let host = world
        .get_resource::<CompiledSurvivalHost>()
        .expect("编译生存宿主必须已安装");
    assert!(world.get_resource::<SimulationState>().is_some());
    assert!(world.get_resource::<PreparedRules>().is_none());
    assert!(
        world
            .get_resource::<GameDefinition>()
            .is_some_and(|definition| definition.rules().is_none()),
        "编译生存路径不准备旧 PreparedRules，原生规则由宿主持有"
    );
    assert!(host.simulation().rules().rule(STARVATION_RULE_ID).is_some());
    assert!(host.simulation().rules().rule(DEATH_RULE_ID).is_some());
    assert!(
        host.frozen_packages().is_some(),
        "原生 API4 包定义应随宿主冻结"
    );
    assert!(world.get_resource::<RuleTick>().is_none());
    assert!(world.get_resource::<RuleFault>().is_none());
    assert!(world.get_resource::<RuleSaveSession>().is_none());
    assert!(world.get_resource::<ReadOnlySession>().is_none());
    assert_eq!(
        world.get_resource::<SimulationRole>().copied(),
        None,
        "权威安装不写入副本/只读角色"
    );
    assert!(
        world.get_resource::<SurvivalDefaults>().is_some(),
        "真实 builder 入口必须提供出生 SurvivalDefaults"
    );

    let archetype = world
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .expect("gameplay 应准备玩家原型");
    let entity = spawn_actor(app.world_mut(), archetype).expect("玩家 Actor 应可生成");
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(41),
        ExactHealth::full(2),
        Hunger::new(0, 10).expect("合法饥饿值"),
    ));

    let mut damage_ticks = Vec::new();
    let mut death_ticks = Vec::new();
    let mut actor_die_ticks = Vec::new();
    for tick in 1..=122u64 {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).expect("新版模拟状态");
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none(), "tick {tick}: {:?}", state.fault());

        let world = app.world_mut();
        for event in world.resource_mut::<Messages<DamageEvent>>().drain() {
            if event.entity == entity {
                damage_ticks.push((tick, event.amount));
            }
        }
        for event in world.resource_mut::<Messages<EventDeath>>().drain() {
            if event.entity == entity {
                death_ticks.push(tick);
            }
        }
        for message in world.resource_mut::<Messages<ActorMessage>>().drain() {
            if message.target == entity && matches!(message.event, ActorEvent::Die) {
                actor_die_ticks.push(tick);
            }
        }
    }

    assert_eq!(damage_ticks, vec![(61, 1), (121, 1)]);
    assert_eq!(death_ticks, vec![121]);
    assert_eq!(actor_die_ticks, vec![122]);
    assert!(app.world().get_entity(entity).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
    assert_eq!(
        simulation::state(app.world()).map(SimulationState::tick),
        Some(122)
    );
    assert!(app.world().get_resource::<RuleTick>().is_none());
    assert!(app.world().get_resource::<RuleSaveSession>().is_none());
}

#[test]
fn input_profile_accepts_preinjected_bridge_input_staging_without_overwrite() {
    let mut app = base_app();
    let bridge_input = InputStaging::new();
    // 模拟 backend::run_headless 在安装插件前注入 bridge.input.clone()。
    app.insert_resource(bridge_input.clone());
    let prepared = CoreGameBuilder::default()
        .profile(&["input", "gameplay", "death", "stable_id"])
        .prepare()
        .expect("含 input 的无体素 gameplay+death+stable_id profile 应准备成功");
    prepared
        .install_compiled_survival(&mut app)
        .expect("预注入桥 InputStaging 不应被误判为预装冲突");

    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_some());
    assert!(app.world().get_resource::<SimulationState>().is_some());
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_none());

    // 原桥句柄与 App 内资源必须仍共享同一个 InputStaging，不能被
    // InputPlugin 的 init_resource 覆盖成新实例。
    let source = InputSourceId(7);
    bridge_input.submit(source, RawInputFrame::default());
    let staging = app.world().resource::<InputStaging>();
    assert_eq!(staging.source_count(), 1);
    assert!(staging.take_for_tick(source).is_some());
}

#[test]
fn with_packages_runs_host_survival_and_lab_package_in_same_fixed_world() {
    let mut app = base_app();
    prepared_authority()
        .install_compiled_survival_with_packages(&mut app, &[lab_fixture()], Budget::default())
        .expect("可信生存与真实 lab API4 包应共同装配成功");

    let (definition, has_thermal, has_heat, has_starvation, frozen) = {
        let host = app.world().resource::<CompiledSurvivalHost>();
        let simulation = host.simulation();
        (
            simulation.definition().clone(),
            simulation.definition().component("lab:thermal").is_some(),
            simulation.rules().rule("lab:heat").is_some(),
            simulation.rules().rule(STARVATION_RULE_ID).is_some(),
            host.frozen_packages().is_some(),
        )
    };
    assert!(has_thermal, "lab 普通包声明应进入冻结定义");
    assert!(has_heat, "lab 普通包规则应进入冻结规则");
    assert!(has_starvation, "可信生存规则应保留在同一宿主");
    assert!(frozen, "普通包装配的完整定义应随宿主冻结");
    assert!(app
        .world()
        .get_resource::<GameDefinition>()
        .is_some_and(|definition| definition.rules().is_none()));
    assert!(app.world().get_resource::<SurvivalDefaults>().is_some());
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_none());
    assert!(app.world().get_resource::<RuleSaveSession>().is_none());

    let dynamic = DynamicWorld::bind(app.world_mut(), &definition)
        .expect("同一 World 应复用已安装的编译定义绑定");

    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .expect("gameplay 应准备玩家原型");
    let player = spawn_actor(app.world_mut(), archetype).expect("玩家 Actor 应可生成");
    app.world_mut().entity_mut(player).insert((
        StableEntityId(41),
        ExactHealth::full(2),
        Hunger::new(0, 10).expect("合法饥饿值"),
    ));
    let (incubator, incubator_id) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("lab 原型应可在同一 World 生成");

    let mut damage_ticks = Vec::new();
    let mut death_ticks = Vec::new();
    let mut actor_die_ticks = Vec::new();
    for tick in 1..=122u64 {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).expect("新版模拟状态");
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none(), "tick {tick}: {:?}", state.fault());

        let world = app.world_mut();
        for event in world.resource_mut::<Messages<DamageEvent>>().drain() {
            if event.entity == player {
                damage_ticks.push((tick, event.amount));
            }
        }
        for event in world.resource_mut::<Messages<EventDeath>>().drain() {
            if event.entity == player {
                death_ticks.push(tick);
            }
        }
        for message in world.resource_mut::<Messages<ActorMessage>>().drain() {
            if message.target == player && matches!(message.event, ActorEvent::Die) {
                actor_die_ticks.push(tick);
            }
        }
    }

    assert_eq!(damage_ticks, vec![(61, 1), (121, 1)]);
    assert_eq!(death_ticks, vec![121]);
    assert_eq!(actor_die_ticks, vec![122]);
    assert!(app.world().get_entity(player).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
    assert_eq!(
        dynamic
            .read_field(app.world(), incubator, LAB_THERMAL, LAB_CURRENT)
            .expect("lab 温控字段应可读取"),
        DynamicValue::I32(20_500)
    );
    let state = sim_state(app.world()).expect("新版模拟状态");
    assert_eq!(state.tick(), 122);
    assert_eq!(
        state.due(incubator_id.0, "lab:heat"),
        None,
        "温控到达目标后条件不再匹配，计时器应失活"
    );
}

#[test]
fn with_packages_malicious_package_is_rejected_without_app_changes() {
    let package = TempPackage::new("rogue");
    package.write(
        "mod.json",
        r#"{"id":"rogue","version":1,"engine_api":4,"load_after":["core"],"rules":["rules/steal.jsonc"]}"#,
    );
    package.write(
        "rules/steal.jsonc",
        r#"{
          "schema": 2,
          "definitions": [{
            "id": "rogue:steal",
            "phase": "engine:simulate",
            "priority": 0,
            "query": { "all": ["core:health"] },
            "when": {
              "all": [{
                "op": "core:lte",
                "left": { "field": "core:health.current" },
                "right": 0
              }]
            },
            "trigger": { "kind": "interval", "ticks": 1 },
            "actions": [{ "op": "gameplay:damage", "amount": 1 }]
          }],
          "overrides": []
        }"#,
    );

    let mut app = base_app();
    let error = prepared_authority()
        .install_compiled_survival_with_packages(&mut app, &[package.path()], Budget::default())
        .expect_err("普通包越权调用保留宿主请求必须拒绝");
    assert_eq!(error.code(), "compiled_survival.packages");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);
}

static TEMP_PACKAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempPackage {
    path: PathBuf,
}

impl TempPackage {
    fn new(label: &str) -> Self {
        let sequence = TEMP_PACKAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-compiled-builder-{}-{label}-{nanos}-{sequence}",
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

#[test]
fn explicit_replica_read_only_and_conflicts_are_rejected_before_any_app_change() {
    // 显式副本 PreparedGame。
    let replica = CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .role(ModuleRole::Replica)
        .prepare()
        .expect("副本 profile 本身可准备");
    let mut app = base_app();
    let error = replica
        .install_compiled_survival(&mut app)
        .expect_err("编译生存首版拒绝显式副本");
    assert_eq!(error.code(), "compiled_survival.role_rejected");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 显式只读 PreparedGame（只读允许的 world profile；角色检查先于 profile 校验）。
    let read_only_prepared = CoreGameBuilder::default()
        .profile(&["world"])
        .role(ModuleRole::ReadOnly)
        .prepare()
        .expect("只读 world profile 可准备");
    let mut app = base_app();
    let error = read_only_prepared
        .install_compiled_survival(&mut app)
        .expect_err("编译生存首版拒绝只读 PreparedGame");
    assert_eq!(error.code(), "compiled_survival.role_rejected");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 目标 App 已带只读会话。
    let mut app = base_app();
    app.insert_resource(ReadOnlySession);
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("只读会话拒绝安装权威编译宿主");
    assert_eq!(error.code(), "compiled_survival.read_only");
    assert!(app.world().contains_resource::<ReadOnlySession>());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 预装新版宿主资源冲突：保留原资源，不能覆盖或半装配。
    let mut app = base_app();
    app.insert_resource(CompiledSurvivalHost::builtin().expect("内置宿主"));
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("预装 CompiledSurvivalHost 必须拒绝");
    assert_eq!(error.code(), "compiled_survival.conflict");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_some());
    assert_no_new_install_state(&app);

    // 仅 DynamicWorld 已绑定定义、但尚未安装 SimulationState/宿主的 World：
    // 旧实现会在 DeathPlugin 的 simulation::install 内 panic 并留下半装配 App。
    let mut app = base_app();
    let binding_host = CompiledSurvivalHost::builtin().expect("内置宿主");
    DynamicWorld::bind_compiled(app.world_mut(), binding_host.simulation())
        .expect("真实预绑定动态世界");
    assert!(DynamicWorld::has_binding(app.world()));
    assert!(app.world().get_resource::<SimulationState>().is_none());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    let entities_before = app.world().entities().len();
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("已绑定 DynamicWorld 的 World 必须拒绝");
    assert_eq!(error.code(), "compiled_survival.conflict");
    assert!(DynamicWorld::has_binding(app.world()));
    assert_eq!(app.world().entities().len(), entities_before);
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 旧写盘会话/旧存档资源冲突必须在任何插件/资源写入前拒绝。
    let mut app = base_app();
    app.insert_resource(RuleSaveSession(None));
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("旧写盘会话必须拒绝");
    assert_eq!(error.code(), "compiled_survival.legacy_save");
    assert!(app.world().contains_resource::<RuleSaveSession>());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    let mut app = base_app();
    app.insert_resource(SaveBlocked);
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("安全卸载阻挡资源必须拒绝");
    assert_eq!(error.code(), "compiled_survival.legacy_save");
    assert!(app.world().contains_resource::<SaveBlocked>());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 预装旧 PreparedRules 资源同样属于旧执行器混用，必须在写入前拒绝。
    let mut app = base_app();
    app.insert_resource(PreparedRules::builtin(true).unwrap());
    let error = prepared_authority()
        .install_compiled_survival(&mut app)
        .expect_err("预装旧 PreparedRules 必须拒绝");
    assert_eq!(error.code(), "compiled_survival.legacy_executor");
    assert!(app.world().get_resource::<PreparedRules>().is_some());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert!(app.world().get_resource::<ActorRuntime>().is_none());
    assert!(app.world().get_resource::<SimulationState>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_none());

    // 已安装 Input 插件本身仍属于预装冲突（只放开单独桥接 InputStaging）。
    let input_prepared = CoreGameBuilder::default()
        .profile(&["input", "gameplay", "death", "stable_id"])
        .prepare()
        .expect("含 input profile 应准备成功");
    let mut app = base_app();
    app.add_plugins(game_core::input::GameInputPlugin);
    let error = input_prepared
        .install_compiled_survival(&mut app)
        .expect_err("已安装 Input 插件仍必须拒绝");
    assert_eq!(error.code(), "compiled_survival.conflict");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);

    // 缺依赖 profile 在准备阶段可成功，安装期显式拒绝且不触碰 App。
    let missing_stable = CoreGameBuilder::default()
        .profile(&["gameplay", "death"])
        .prepare()
        .expect("gameplay+death 缺 stable_id 仍可准备，由编译安装入口校验拒绝");
    let mut app = base_app();
    let error = missing_stable
        .install_compiled_survival(&mut app)
        .expect_err("缺少 stable_id 必须拒绝");
    assert_eq!(error.code(), "compiled_survival.missing_dependency");
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert_no_new_install_state(&app);
}

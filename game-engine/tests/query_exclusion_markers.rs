//! 动态规则读查询的宿主强类型排除标记独立回归。

use bevy::ecs::component::Component;
use bevy::ecs::system::{RunSystemOnce, SystemParamBuilder};
use bevy::ecs::world::World;
use bevy::prelude::{App, FixedUpdate, MinimalPlugins};
use game_engine::definition::{
    CompiledSimulation, DeclarationFile, HostAuthorization, RuleCapabilities,
};
use game_engine::dynamic::{DynamicError, DynamicWorld, RuleReadParam, RuleReadQuery, RuleReadRow};
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::simulation::{install, state, Budget};

const ENGINE_MANIFEST: &str = include_str!("fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str = include_str!("fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str = include_str!("fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str = include_str!("fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("fixtures/incubator/lab/views/thermal.jsonc");

#[derive(Component)]
struct Excluded;

fn fixture() -> CompiledSimulation {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("API4 预检成功");
    preflight
        .compile_simulation(
            &[
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            ],
            &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("共享温控夹具装配成功")
}

fn run_query(world: &mut World, query: &RuleReadQuery) -> Result<Vec<RuleReadRow>, DynamicError> {
    let system = (query.param_builder(),)
        .build_state(world)
        .build_system(|param: RuleReadParam<'_, '_>| param.readings());
    world.run_system_once(system).unwrap()
}

fn run_query_bounded(
    world: &mut World,
    query: &RuleReadQuery,
    limit: usize,
) -> Result<Vec<RuleReadRow>, DynamicError> {
    let system = (query.param_builder(),)
        .build_state(world)
        .build_system(move |param: RuleReadParam<'_, '_>| param.readings_bounded(limit));
    world.run_system_once(system).unwrap()
}

#[test]
fn marker_filters_query_before_budget_and_toggles_repeatedly() {
    let simulation = fixture();
    let mut world = World::new();
    let binding = DynamicWorld::bind(&mut world, simulation.definition()).unwrap();
    let (first, first_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    let (second, second_id) = binding
        .spawn_from_prototype(&mut world, "lab:incubator")
        .unwrap();
    DynamicWorld::register_query_exclusion_marker::<Excluded>(&mut world);
    let query = binding
        .rule_read_query(simulation.rules().rule("lab:heat").unwrap())
        .unwrap()
        .with_world_exclusion_markers(&world)
        .unwrap();

    assert_eq!(run_query(&mut world, &query).unwrap().len(), 2);
    assert_eq!(
        run_query_bounded(&mut world, &query, 1).map(|_| ()),
        Err(DynamicError::QueryBudgetExceeded { limit: 1 })
    );

    world.entity_mut(first).insert(Excluded);
    let rows = run_query(&mut world, &query).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].stable_id, second_id);
    assert_eq!(
        run_query_bounded(&mut world, &query, 1).unwrap().len(),
        1,
        "被排除实体在预算计数前过滤，不应占用读取预算"
    );

    world.entity_mut(first).remove::<Excluded>();
    assert_eq!(run_query(&mut world, &query).unwrap().len(), 2);
    assert_eq!(
        run_query_bounded(&mut world, &query, 1).map(|_| ()),
        Err(DynamicError::QueryBudgetExceeded { limit: 1 })
    );

    world.entity_mut(first).insert(Excluded);
    world.entity_mut(second).insert(Excluded);
    assert!(run_query(&mut world, &query).unwrap().is_empty());
    assert!(
        run_query_bounded(&mut world, &query, 0).unwrap().is_empty(),
        "全部匹配被排除时零预算查询仍合法"
    );

    world.entity_mut(first).remove::<Excluded>();
    world.entity_mut(second).remove::<Excluded>();
    let rows = run_query(&mut world, &query).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.stable_id).collect::<Vec<_>>(),
        vec![first_id, second_id]
    );
}

#[test]
fn exclusion_configuration_is_optional_and_world_scoped() {
    let simulation = fixture();
    let mut world_a = World::new();
    let mut world_b = World::new();
    let binding_a = DynamicWorld::bind(&mut world_a, simulation.definition()).unwrap();
    let binding_b = DynamicWorld::bind(&mut world_b, simulation.definition()).unwrap();
    let (entity_a, _) = binding_a
        .spawn_from_prototype(&mut world_a, "lab:incubator")
        .unwrap();
    let (entity_b, _) = binding_b
        .spawn_from_prototype(&mut world_b, "lab:incubator")
        .unwrap();
    DynamicWorld::register_query_exclusion_marker::<Excluded>(&mut world_a);
    world_a.entity_mut(entity_a).insert(Excluded);
    world_b.entity_mut(entity_b).insert(Excluded);
    let rule = simulation.rules().rule("lab:heat").unwrap();

    let query_a = binding_a
        .rule_read_query(rule)
        .unwrap()
        .with_world_exclusion_markers(&world_a)
        .unwrap();
    assert!(run_query(&mut world_a, &query_a).unwrap().is_empty());

    let query_b = binding_b
        .rule_read_query(rule)
        .unwrap()
        .with_world_exclusion_markers(&world_b)
        .unwrap();
    assert_eq!(
        run_query(&mut world_b, &query_b).unwrap().len(),
        1,
        "World A 的排除配置不得泄漏到 World B；未登记时保持原行为"
    );

    let foreign = binding_a
        .rule_read_query(rule)
        .unwrap()
        .with_world_exclusion_markers(&world_b);
    assert!(
        matches!(foreign, Err(DynamicError::CrossWorld)),
        "查询凭据不得读取另一个 World 的排除配置"
    );

    let foreign_system = (query_a.param_builder(),)
        .build_state(&mut world_b)
        .build_system(|param: RuleReadParam<'_, '_>| param.readings());
    let result: Result<Vec<RuleReadRow>, DynamicError> =
        world_b.run_system_once(foreign_system).unwrap();
    assert_eq!(result, Err(DynamicError::CrossWorld));
}

#[test]
fn runtime_exclusion_cancels_and_restarts_interval_timer_repeatedly() {
    let simulation = fixture();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    DynamicWorld::register_query_exclusion_marker::<Excluded>(app.world_mut());
    let dynamic = install(&mut app, simulation, Budget::default()).expect("安装规则运行时");
    app.finish();
    app.cleanup();
    let (entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .unwrap();
    let rule = "lab:heat";
    let step = |app: &mut App| {
        app.world_mut().run_schedule(FixedUpdate);
        assert!(state(app.world()).unwrap().fault().is_none());
    };

    step(&mut app);
    assert_eq!(state(app.world()).unwrap().due(stable.0, rule), Some(6));

    app.world_mut().entity_mut(entity).insert(Excluded);
    step(&mut app);
    let runtime = state(app.world()).unwrap();
    assert_eq!(runtime.tick(), 2);
    assert_eq!(runtime.due(stable.0, rule), None);

    app.world_mut().entity_mut(entity).remove::<Excluded>();
    step(&mut app);
    assert_eq!(state(app.world()).unwrap().due(stable.0, rule), Some(8));

    app.world_mut().entity_mut(entity).insert(Excluded);
    step(&mut app);
    assert_eq!(state(app.world()).unwrap().due(stable.0, rule), None);

    app.world_mut().entity_mut(entity).remove::<Excluded>();
    step(&mut app);
    let runtime = state(app.world()).unwrap();
    assert_eq!(runtime.tick(), 5);
    assert_eq!(runtime.due(stable.0, rule), Some(10));

    for _ in 0..5 {
        step(&mut app);
    }
    let runtime = state(app.world()).unwrap();
    assert_eq!(runtime.tick(), 10);
    assert_eq!(runtime.due(stable.0, rule), Some(15));
}

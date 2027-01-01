//! 默认步预算回归：大批到期命令整批拒绝并锁定故障世界。
use bevy::prelude::*;
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::simulation::{state as sim_state, RuntimeFault, DEFAULT_MAX_COMMANDS};

use crate::app::CoreGameBuilder;
use crate::gameplay::Hunger;
use crate::privacy::ExactHealth;
use crate::simulation_rules::{checkpoint, CompiledSurvivalHost};

#[test]
fn default_budget_rejects_large_due_batch_and_blocks_checkpoint() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主"));
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(100_001);

    let count = 100_000u64;
    let mut sample = None;
    {
        let world = app.world_mut();
        for id in 1..=count {
            let entity = world
                .spawn((
                    StableEntityId(id),
                    ExactHealth::full(2),
                    Hunger::new(0, 10).unwrap(),
                ))
                .id();
            sample.get_or_insert(entity);
        }
    }
    let sample = sample.unwrap();
    for _ in 0..60 {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).unwrap();
        assert!(state.fault().is_none(), "{:?}", state.fault());
    }
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert!(
        matches!(
            state.fault(),
            Some(RuntimeFault::BudgetExceeded {
                resource: "commands",
                limit,
                actual,
                ..
            }) if *limit == DEFAULT_MAX_COMMANDS && *actual > *limit
        ),
        "{:?}",
        state.fault()
    );
    assert_eq!(state.tick(), 60);
    assert_eq!(app.world().get::<ExactHealth>(sample).unwrap().current, 2);
    assert!(app
        .world()
        .resource::<Messages<crate::gameplay::DamageEvent>>()
        .is_empty());
    assert!(checkpoint::capture(app.world_mut()).is_err());
}

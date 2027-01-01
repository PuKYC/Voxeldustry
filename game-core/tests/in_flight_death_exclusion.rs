//! 在途死亡主体从动态规则读查询排除的独立回归。
//!
//! 死亡受理后主体仍可能因 Actor 未确认而停留在 `PendingDespawn`。下一步必须
//! 不再观察/求值该主体，从而取消间隔计时与请求；同一步受理死亡的既有激活状态
//! 仍保留在快照中，并在下一步剔除。

use bevy::prelude::*;
use game_core::app::CoreGameBuilder;
use game_core::gameplay::Hunger;
use game_core::privacy::ExactHealth;
use game_core::simulation_rules::storage::DynamicSurvivalStorage;
use game_core::simulation_rules::{CompiledSurvivalHost, DEATH_RULE_ID, STARVATION_RULE_ID};
use game_engine::actor::{spawn_actor, ActorMessage, ActorRuntime, ActorSet};
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::simulation::runtime::capture;
use game_engine::simulation::{self, state as sim_state};

const STABLE: u64 = 42;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(CompiledSurvivalHost::dynamic_builtin().unwrap());
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    // 丢弃 actor.die 投递，模拟 Actor 未确认的在途死亡；主体保持在 PendingDespawn。
    app.add_systems(
        FixedUpdate,
        (|mut inbox: ResMut<Messages<ActorMessage>>| inbox.clear())
            .after(ActorSet::Collect)
            .before(ActorSet::UpdateCapabilities),
    );
    app
}

fn spawn_target(app: &mut App) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut()
        .entity_mut(entity)
        .insert(StableEntityId(STABLE));
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(STABLE + 1);
    let storage = app.world().resource::<DynamicSurvivalStorage>().clone();
    storage
        .initialize(
            app.world_mut(),
            entity,
            ExactHealth { current: 1, max: 1 },
            Hunger::new(0, 10).unwrap(),
        )
        .unwrap();
    entity
}

fn step_checked(app: &mut App, tick: u64) {
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), tick);
    assert!(state.fault().is_none(), "tick {tick}: {:?}", state.fault());
}

#[test]
fn in_flight_death_is_excluded_next_step_without_losing_same_step_snapshot_state() {
    let mut app = app();
    let entity = spawn_target(&mut app);
    let storage = app.world().resource::<DynamicSurvivalStorage>().clone();

    for tick in 1..=60 {
        step_checked(&mut app, tick);
        assert!(simulation::requests(app.world())
            .unwrap()
            .simulate()
            .is_empty());
        assert!(simulation::requests(app.world())
            .unwrap()
            .reaction()
            .is_empty());
    }

    // 第 61 步：饥饿间隔触发伤害请求，动态生命降到 0，同一步 reaction 受理死亡。
    step_checked(&mut app, 61);
    assert!(app.world().get_entity(entity).is_ok(), "死亡应处于在途状态");
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.due(STABLE, STARVATION_RULE_ID), Some(121));
    assert!(state.entered(STABLE, DEATH_RULE_ID));
    assert_eq!(
        storage
            .read_health(app.world(), entity)
            .unwrap()
            .unwrap()
            .current,
        0
    );
    let output = simulation::requests(app.world()).unwrap();
    assert_eq!(output.simulate().len(), 1);
    assert_eq!(output.reaction().len(), 1);

    // 同一步死亡受理后的激活状态必须进入快照，供恢复路径校验与继续运行。
    let snapshot = capture(app.world()).unwrap();
    assert_eq!(snapshot.tick, 61);
    assert!(snapshot.rule_timers.iter().any(|timer| {
        timer.entity == StableEntityId(STABLE)
            && timer.rule == STARVATION_RULE_ID
            && timer.remaining_ticks == 60
    }));
    assert!(snapshot.entered.iter().any(|entered| {
        entered.entity == StableEntityId(STABLE) && entered.rule == DEATH_RULE_ID
    }));

    // 第 62 步：主体仍留在 World，但带 PendingDespawn 标记，不再被规则查询观察。
    step_checked(&mut app, 62);
    assert!(app.world().get_entity(entity).is_ok());
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.due(STABLE, STARVATION_RULE_ID), None);
    assert!(!state.entered(STABLE, DEATH_RULE_ID));
    assert!(simulation::requests(app.world())
        .unwrap()
        .simulate()
        .is_empty());
    assert!(simulation::requests(app.world())
        .unwrap()
        .reaction()
        .is_empty());
    let snapshot = capture(app.world()).unwrap();
    assert_eq!(snapshot.tick, 62);
    assert!(snapshot.rule_timers.is_empty());
    assert!(snapshot.entered.is_empty());

    // 跑到原本下一次饥饿间隔到期步 121：在途主体不得再发请求或重新计时。
    for tick in 63..=121 {
        step_checked(&mut app, tick);
        assert!(app.world().get_entity(entity).is_ok());
        assert!(
            simulation::requests(app.world())
                .unwrap()
                .simulate()
                .is_empty(),
            "tick {tick}: 在途死亡主体不得再次触发间隔请求"
        );
        assert!(simulation::requests(app.world())
            .unwrap()
            .reaction()
            .is_empty());
    }
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.due(STABLE, STARVATION_RULE_ID), None);
    assert!(!state.entered(STABLE, DEATH_RULE_ID));
    assert_eq!(
        storage
            .read_health(app.world(), entity)
            .unwrap()
            .unwrap()
            .current,
        0
    );
}

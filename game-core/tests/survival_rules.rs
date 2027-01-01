//! Public API acceptance: replay the same inputs through independently restored worlds.
use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    gameplay::{DamageEvent, Deaths, EventDeath, Hunger},
    privacy::ExactHealth,
    simulation_rules::{checkpoint, CompiledSurvivalHost, STARVATION_RULE_ID},
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    identity::{StableEntityId, StableIdAllocator},
    rules::planner_calls_on_current_thread,
    simulation::{
        self,
        runtime::{capture as capture_engine, restore_candidate},
        state as sim_state, Budget, RuntimeFault,
    },
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Case {
    entity: u64,
    actor: String,
    health: i32,
    hunger: i32,
    period: u32,
    changes: Vec<Change>,
    split_after: Vec<u64>,
    until: u64,
    expected: Events,
}

#[derive(Deserialize)]
struct Change {
    tick: u64,
    hunger: i32,
}

#[derive(Default, Deserialize, Debug, Eq, PartialEq)]
struct Events {
    damage_ticks: Vec<u64>,
    death_accepted_ticks: Vec<u64>,
    actor_die_ticks: Vec<u64>,
    removed_ticks: Vec<u64>,
    deaths: u32,
}

fn simulation() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主"));
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(1000);
    app
}

fn advance(app: &mut App) {
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).expect("新版模拟状态");
    assert!(state.fault().is_none(), "{:?}", state.fault());
}

fn tick(app: &App) -> u64 {
    sim_state(app.world()).expect("新版模拟状态").tick()
}

fn state_hash(world: &mut World) -> [u8; 32] {
    let snapshot = checkpoint::capture(world).expect("健康世界必须可捕获检查点");
    *blake3::hash(&snapshot.encode().expect("检查点必须可编码")).as_bytes()
}

fn run(case: &Case, cut: Option<u64>) -> Vec<[u8; 32]> {
    assert_eq!(case.period, 60, "可信 core 饥饿规则固定 60 tick 周期");
    let mut app = simulation();
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id(&case.actor)
        .unwrap();
    let spawned = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(spawned).insert((
        StableEntityId(case.entity),
        ExactHealth::full(case.health),
        Hunger::new(case.hunger, 10).unwrap(),
    ));
    let mut entity = Some(spawned);
    let mut events = Events::default();
    let mut hashes = Vec::new();
    for tick in 1..=case.until {
        for change in case.changes.iter().filter(|c| c.tick == tick) {
            let entity = entity.expect("hunger change requires a live entity");
            app.world_mut()
                .get_mut::<Hunger>(entity)
                .unwrap()
                .set_current(change.hunger);
        }
        let alive = entity.is_some_and(|entity| app.world().get_entity(entity).is_ok());
        advance(&mut app);
        let world = app.world_mut();
        assert_eq!(tick_of_world(world), tick);
        for event in world.resource_mut::<Messages<DamageEvent>>().drain() {
            let entity = entity.expect("damage requires a live entity");
            assert_eq!((event.entity, event.amount), (entity, 1));
            events.damage_ticks.push(tick);
        }
        for event in world.resource_mut::<Messages<EventDeath>>().drain() {
            let entity = entity.expect("death acceptance requires a live entity");
            assert_eq!(event.entity, entity);
            events.death_accepted_ticks.push(tick);
        }
        for event in world.resource_mut::<Messages<ActorMessage>>().drain() {
            if matches!(event.event, ActorEvent::Die) {
                let entity = entity.expect("actor death requires a live entity");
                assert_eq!(event.target, entity);
                events.actor_die_ticks.push(tick);
            }
        }
        if alive && entity.is_some_and(|entity| world.get_entity(entity).is_err()) {
            events.removed_ticks.push(tick);
            entity = None;
        }
        let digest = state_hash(world);
        hashes.push(digest);
        if cut == Some(tick) {
            let saved = checkpoint::capture(world).unwrap();
            let calls = planner_calls_on_current_thread();
            let candidate = simulation();
            let (mut restored, _dynamic) =
                checkpoint::restore(&saved, candidate).expect("检查点必须可恢复");
            assert_eq!(planner_calls_on_current_thread(), calls);
            let world = restored.world_mut();
            let expected = usize::from(entity.is_some());
            let matches: Vec<Entity> = world
                .query::<(Entity, &StableEntityId)>()
                .iter(world)
                .filter_map(|(candidate, id)| (id.0 == case.entity).then_some(candidate))
                .collect();
            assert_eq!(
                matches.len(),
                expected,
                "cut={cut:?}, tick={tick}, previously_removed={}",
                entity.is_none()
            );
            entity = matches.first().copied();
            assert_eq!(state_hash(world), *hashes.last().unwrap());
            app = restored;
        }
    }
    events.deaths = app.world().resource::<Deaths>().count;
    assert_eq!(events, case.expected);
    hashes
}

fn tick_of_world(world: &World) -> u64 {
    sim_state(world).expect("新版模拟状态").tick()
}

#[test]
fn timeline_and_independent_restarts() {
    let case: Case =
        serde_json::from_str(include_str!("fixtures/rules/starvation_timeline.json")).unwrap();
    let baseline = run(&case, None);
    for &cut in &case.split_after {
        assert_eq!(run(&case, Some(cut)), baseline, "cut={cut}");
    }
}

#[test]
fn rfc_minimal_death_timeline_and_boundary_checkpoints() {
    let case: Case =
        serde_json::from_str(include_str!("fixtures/pr1/rfc_minimal_death_timeline.json")).unwrap();
    let baseline = run(&case, None);
    for &cut in &case.split_after {
        assert_eq!(run(&case, Some(cut)), baseline, "cut={cut}");
    }
}

#[test]
fn fixed_clock_obeys_pause_and_catch_up() {
    use bevy::time::TimeUpdateStrategy;
    let mut app = simulation();
    let dt = app.world().resource::<Time<Fixed>>().timestep();
    // 允许测试帧一次补齐 60 步，避免虚拟时钟默认的 250 ms 截断。
    app.world_mut()
        .resource_mut::<Time<Virtual>>()
        .set_max_delta(dt * 60);
    let e = app
        .world_mut()
        .spawn((
            StableEntityId(1),
            ExactHealth::full(3),
            Hunger::new(0, 10).unwrap(),
        ))
        .id();
    for (steps, pause, expected_tick, hp) in [
        (0, false, 0, 3),
        (1, false, 1, 3),
        (3, true, 1, 3),
        (60, false, 61, 2),
    ] {
        let mut clock = app.world_mut().resource_mut::<Time<Virtual>>();
        if pause {
            clock.pause();
        } else {
            clock.unpause();
        }
        app.insert_resource(TimeUpdateStrategy::ManualDuration(dt * steps))
            .update();
        assert_eq!(tick(&app), expected_tick);
        assert_eq!(app.world().get::<ExactHealth>(e).unwrap().current, hp);
    }
}

#[test]
fn eligibility_is_reset_by_removal_and_entity_reuse() {
    let mut app = simulation();
    let starving = Hunger::new(0, 10).unwrap();
    let first = app
        .world_mut()
        .spawn((StableEntityId(1), ExactHealth::full(3)))
        .id();
    advance(&mut app); // tick 1
    app.world_mut().entity_mut(first).insert(starving);
    advance(&mut app); // tick 2：计时到 tick 62
    assert_eq!(tick(&app), 2);
    app.world_mut().entity_mut(first).remove::<Hunger>();
    advance(&mut app); // tick 3：条件退出取消计时
    for _ in 0..60 {
        advance(&mut app); // tick 4..=63
    }
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);
    app.world_mut().entity_mut(first).insert(starving);
    advance(&mut app); // tick 64：重新开始计时，截止 tick 124
    assert_eq!(tick(&app), 64);
    for _ in 0..59 {
        advance(&mut app); // tick 65..=123
    }
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);
    advance(&mut app); // tick 124：到期扣血
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 2);
    app.world_mut().despawn(first);
    advance(&mut app); // tick 125：清除主体计时
    checkpoint::capture(app.world_mut()).expect("despawned subject timer must be cleared");
    let second = app
        .world_mut()
        .spawn((StableEntityId(2), ExactHealth::full(3), starving))
        .id();
    advance(&mut app); // tick 126：新实体从此刻开始计时，截止 tick 186
    for _ in 0..59 {
        advance(&mut app); // tick 127..=185
        assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 3);
    }
    advance(&mut app); // tick 186
    assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 2);
}

#[test]
fn overflow_locks_the_world_before_damage() {
    let compiled = game_core::simulation_rules::compile_survival_simulation().unwrap();
    let mut live = App::new();
    live.add_plugins(MinimalPlugins);
    live.insert_resource(Time::<Fixed>::from_hz(60.0));
    simulation::install(&mut live, compiled.clone(), Budget::default()).unwrap();
    live.finish();
    live.cleanup();
    live.world_mut().init_resource::<StableIdAllocator>();
    live.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(2);
    live.world_mut().spawn((
        StableEntityId(1),
        ExactHealth::full(3),
        Hunger::new(0, 10).unwrap(),
    ));
    let mut snapshot = capture_engine(live.world()).unwrap();
    snapshot.tick = u64::MAX;
    snapshot.next_entity_id = 2;
    snapshot.rule_timers.clear();
    snapshot.entered.clear();
    snapshot.validate().unwrap();

    let mut candidate = App::new();
    candidate.add_plugins(MinimalPlugins);
    candidate.insert_resource(Time::<Fixed>::from_hz(60.0));
    simulation::install(&mut candidate, compiled, Budget::default()).unwrap();
    candidate.finish();
    candidate.cleanup();
    let (mut restored, _dynamic) = restore_candidate(&snapshot, candidate).unwrap();
    restored.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(restored.world()).unwrap();
    assert!(matches!(state.fault(), Some(RuntimeFault::TickOverflow)));
    assert_eq!(state.tick(), u64::MAX);
    let restored_entity = restored
        .world_mut()
        .query::<(Entity, &StableEntityId)>()
        .iter(restored.world())
        .find_map(|(entity, id)| (id.0 == 1).then_some(entity))
        .unwrap();
    assert_eq!(
        restored
            .world()
            .get::<ExactHealth>(restored_entity)
            .unwrap()
            .current,
        3
    );
    assert!(capture_engine(restored.world()).is_err());
}

#[test]
fn r04_missing_health_does_not_tick_and_timer_starts_when_health_is_added() {
    let mut app = simulation();
    let entity = app
        .world_mut()
        .spawn((StableEntityId(1), Hunger::new(0, 10).unwrap()))
        .id();
    for _ in 0..5 {
        advance(&mut app);
    }
    assert_eq!(tick(&app), 5);
    assert!(app.world().get::<ExactHealth>(entity).is_none());
    assert!(app
        .world_mut()
        .resource_mut::<Messages<DamageEvent>>()
        .drain()
        .next()
        .is_none());

    app.world_mut()
        .entity_mut(entity)
        .insert(ExactHealth::full(3));
    advance(&mut app); // tick 6：补齐生命后才开始计时，截止 tick 66
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 3);
    for _ in 0..59 {
        advance(&mut app); // tick 7..=65
        assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 3);
    }
    assert!(app
        .world_mut()
        .resource_mut::<Messages<DamageEvent>>()
        .drain()
        .next()
        .is_none());
    advance(&mut app); // tick 66：到期扣 1
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 2);
}

#[test]
fn r05_removed_and_despawned_timers_do_not_leak_to_new_entities() {
    let mut app = simulation();
    let starving = Hunger::new(0, 10).unwrap();
    let first = app
        .world_mut()
        .spawn((StableEntityId(1), ExactHealth::full(3), starving))
        .id();
    advance(&mut app); // tick 1，截止 tick 61
    app.world_mut().entity_mut(first).remove::<Hunger>();
    for _ in 0..60 {
        advance(&mut app); // tick 2..=61：原截止步不得伤害
    }
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);

    app.world_mut().entity_mut(first).insert(starving);
    advance(&mut app); // tick 62 重新开始计时，截止 tick 122
    for _ in 0..59 {
        advance(&mut app); // tick 63..=121
        assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);
    }
    advance(&mut app); // tick 122 扣血
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 2);

    app.world_mut().despawn(first);
    advance(&mut app); // tick 123：观察移除并清空原索引
    checkpoint::capture(app.world_mut()).expect("despawned subject timer must be cleared");

    let second = app
        .world_mut()
        .spawn((StableEntityId(2), ExactHealth::full(3), starving))
        .id();
    advance(&mut app); // tick 124，新实体从此刻开始计时，截止 tick 184
    for _ in 0..59 {
        advance(&mut app); // tick 125..=183：旧截止 tick 不得触发
        assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 3);
    }
    assert_eq!(tick(&app), 183);
    advance(&mut app); // tick 184 新实体自己的到期
    assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 2);
}

fn player_with(app: &mut App, health: i32, hunger: i32) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(42),
        ExactHealth::full(health),
        Hunger::new(hunger, 10).unwrap(),
    ));
    entity
}

fn hungry(app: &mut App, entity: Entity, value: i32) {
    app.world_mut()
        .get_mut::<Hunger>(entity)
        .unwrap()
        .set_current(value);
}

fn health(app: &App, entity: Entity) -> i32 {
    app.world().get::<ExactHealth>(entity).unwrap().current
}

#[test]
fn timeline_100_160_220_221() {
    let mut app = simulation();
    let e = player_with(&mut app, 2, 1);
    for _ in 0..99 {
        advance(&mut app);
    }
    hungry(&mut app, e, 0);
    for _ in 0..60 {
        advance(&mut app);
    }
    assert_eq!(tick(&app), 159);
    assert_eq!(health(&app, e), 2);
    hungry(&mut app, e, 0);
    advance(&mut app);
    assert_eq!(tick(&app), 160);
    assert_eq!(health(&app, e), 1);
    for _ in 0..60 {
        advance(&mut app);
    }
    assert_eq!(tick(&app), 220);
    assert_eq!(health(&app, e), 0);
    assert!(app.world().get_entity(e).is_ok());
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    advance(&mut app);
    assert!(app.world().get_entity(e).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
}

#[test]
fn external_and_starvation_damage_settle_death_once() {
    let mut app = simulation();
    let entity = player_with(&mut app, 2, 0);
    for _ in 0..60 {
        advance(&mut app);
    }
    assert_eq!(tick(&app), 60);
    assert_eq!(health(&app, entity), 2);
    app.world_mut()
        .write_message(DamageEvent { entity, amount: 1 });
    advance(&mut app);
    assert_eq!(tick(&app), 61);
    assert_eq!(health(&app, entity), 0);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    advance(&mut app);
    assert!(app.world().get_entity(entity).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
}

#[test]
fn cancel_on_due_tick_and_reenter() {
    let mut app = simulation();
    let e = player_with(&mut app, 2, 0);
    for _ in 0..60 {
        advance(&mut app);
    }
    assert_eq!(tick(&app), 60);
    assert_eq!(health(&app, e), 2);
    hungry(&mut app, e, 1);
    advance(&mut app); // tick 61：到期前满足条件退出，计时取消
    assert_eq!(tick(&app), 61);
    assert_eq!(health(&app, e), 2);
    hungry(&mut app, e, 0);
    advance(&mut app); // tick 62：重新开始计时，截止 tick 122
    assert_eq!(tick(&app), 62);
    for _ in 0..59 {
        advance(&mut app); // tick 63..=121
        assert_eq!(health(&app, e), 2);
    }
    advance(&mut app); // tick 122
    assert_eq!(health(&app, e), 1);
    app.world_mut().entity_mut(e).remove::<Hunger>();
    for _ in 0..60 {
        advance(&mut app); // tick 123..=182
    }
    assert_eq!(health(&app, e), 1);
}

#[test]
fn identity_faults_stop_the_phase_before_damage_and_block_checkpoints() {
    for role in [
        game_core::simulation_rules::SimulationRole::OfflineAuthority,
        game_core::simulation_rules::SimulationRole::ServerAuthority,
    ] {
        let mut sim = simulation();
        sim.insert_resource(role);
        sim.world_mut()
            .spawn((StableEntityId(7), ExactHealth::full(2)));
        advance(&mut sim);
        let target = sim
            .world_mut()
            .spawn((StableEntityId(7), ExactHealth::full(2)))
            .id();
        sim.world_mut().write_message(DamageEvent {
            entity: target,
            amount: 1,
        });
        sim.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(sim.world()).unwrap();
        assert!(state.fault().is_some(), "role={role:?}");
        let tick_before = state.tick();
        assert_eq!(health(&sim, target), 2);
        assert!(checkpoint::capture(sim.world_mut()).is_err());
        sim.world_mut().run_schedule(FixedUpdate);
        assert_eq!(sim_state(sim.world()).unwrap().tick(), tick_before);
    }
}

#[test]
fn replica_and_read_only_skip_default_and_survival_damage() {
    for role in [
        game_core::simulation_rules::SimulationRole::ClientReplica,
        game_core::simulation_rules::SimulationRole::ReadOnly,
    ] {
        let mut app = simulation();
        app.insert_resource(role);
        let entity = app.world_mut().spawn(ExactHealth::full(1)).id();
        app.world_mut()
            .write_message(DamageEvent { entity, amount: 2 });
        advance(&mut app);
        advance(&mut app);
        assert_eq!(health(&app, entity), 1);
        assert_eq!(tick(&app), 0);
        assert_eq!(app.world().resource::<Deaths>().count, 0);
    }
}

#[test]
fn baseline_death_trace_preserves_stable_id_order() {
    let mut app = simulation();
    let mut ids = std::collections::HashMap::new();
    for (id, current) in [(7, 0), (4, -2), (3, 1), (8, 2)] {
        let entity = app
            .world_mut()
            .spawn((StableEntityId(id), ExactHealth { current, max: 2 }))
            .id();
        ids.insert(entity, id);
        if id == 8 {
            for _ in 0..2 {
                app.world_mut()
                    .write_message(DamageEvent { entity, amount: 1 });
            }
        }
    }
    advance(&mut app);
    advance(&mut app);
    assert_eq!(app.world().resource::<Deaths>().count, 3);
    let events = app.world().resource::<Messages<EventDeath>>();
    let actual: Vec<_> = events
        .get_cursor()
        .read(events)
        .map(|event| ids[&event.entity])
        .collect();
    assert_eq!(actual, [4, 7, 8]);
}

#[test]
fn r01_initial_health_one_zero_minus_one_death_requests() {
    for (current, expected) in [(1, 0u32), (0, 1), (-1, 1)] {
        let mut sim = simulation();
        let entity = sim
            .world_mut()
            .spawn((StableEntityId(42), ExactHealth { current, max: 3 }))
            .id();
        let mut accepted = 0;
        for _ in 0..2 {
            advance(&mut sim);
            let world = sim.world_mut();
            accepted += world.resource_mut::<Messages<EventDeath>>().drain().count() as u32;
        }
        assert_eq!(accepted, expected, "health={current} Death events");
        assert_eq!(
            sim.world().resource::<Deaths>().count,
            expected,
            "health={current} deaths"
        );
        if current == 1 {
            assert_eq!(health(&sim, entity), 1);
            assert!(sim.world().get_entity(entity).is_ok());
        } else {
            assert!(
                sim.world().get_entity(entity).is_err(),
                "health={current} 无 Actor 应在当步清理"
            );
        }
    }
}

#[test]
fn r07_interval_preserves_due_tick_on_repeated_writes() {
    let mut sim = simulation();
    let entity = player_with(&mut sim, 2, 0);
    advance(&mut sim);
    assert_eq!(tick(&sim), 1);
    let state = sim_state(sim.world()).unwrap();
    assert_eq!(state.due(42, STARVATION_RULE_ID), Some(61));
    for _ in 0..59 {
        // tick 2..=60 持续写同一饥饿值：截止步保持 61。
        hungry(&mut sim, entity, 0);
        advance(&mut sim);
        assert_eq!(health(&sim, entity), 2);
        assert_eq!(
            sim_state(sim.world()).unwrap().due(42, STARVATION_RULE_ID),
            Some(61)
        );
    }
    assert_eq!(tick(&sim), 60);
    hungry(&mut sim, entity, 0);
    advance(&mut sim);
    assert_eq!(tick(&sim), 61);
    assert_eq!(health(&sim, entity), 1, "应在原截止步 61 扣血");
}

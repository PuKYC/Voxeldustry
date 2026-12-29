//! Public API acceptance: replay the same inputs through independently restored worlds.
use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    privacy::ExactHealth,
    rules::{
        source::{rules_checksum_v2, Options},
        DamageEvent, Deaths, EventDeath, Hunger, RuleCheckpoint, RuleFault, RuleTick,
    },
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    identity::StableEntityId,
    rules::planner_calls_on_current_thread,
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

fn builder() -> CoreGameBuilder {
    CoreGameBuilder::default().profile(&["death"])
}

fn simulation(period: u32) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    builder()
        .offline_rule_options(Options {
            interval_ticks: Some(period),
            ..Options::survival(true)
        })
        .prepare()
        .unwrap()
        .install(&mut app);
    app
}

fn advance(app: &mut App) {
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<RuleFault>().0, None);
}

fn run(case: &Case, cut: Option<u64>) -> Vec<[u8; 32]> {
    let mut app = simulation(case.period);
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
        assert_eq!(world.resource::<RuleTick>().0, tick);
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
        hashes.push(rules_checksum_v2(world));
        if cut == Some(tick) {
            let saved = RuleCheckpoint::freeze(world).unwrap();
            let calls = planner_calls_on_current_thread();
            app = builder().restore_simulation(&saved).unwrap();
            assert_eq!(planner_calls_on_current_thread(), calls);
            let world = app.world_mut();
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
            assert_eq!(rules_checksum_v2(world), *hashes.last().unwrap());
        }
    }
    events.deaths = app.world().resource::<Deaths>().count;
    assert_eq!(events, case.expected);
    hashes
}

#[test]
fn timeline_and_independent_restarts() {
    let mut case: Case =
        serde_json::from_str(include_str!("fixtures/rules/starvation_timeline.json")).unwrap();
    let baseline = run(&case, None);
    for &cut in &case.split_after {
        assert_eq!(run(&case, Some(cut)), baseline, "cut={cut}");
    }
    case.period = 30;
    case.expected.damage_ticks = vec![130, 160];
    case.expected.death_accepted_ticks = vec![160];
    case.expected.actor_die_ticks = vec![161];
    case.expected.removed_ticks = vec![161];
    assert_eq!(run(&case, None), run(&case, Some(159)));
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
    let mut app = simulation(2);
    let dt = app.world().resource::<Time<Fixed>>().timestep();
    let e = app
        .world_mut()
        .spawn((
            StableEntityId(1),
            ExactHealth::full(3),
            Hunger::new(0, 10).unwrap(),
        ))
        .id();
    for (steps, pause, tick, hp) in [
        (0, false, 0, 3),
        (1, false, 1, 3),
        (3, true, 1, 3),
        (3, false, 4, 2),
    ] {
        let mut clock = app.world_mut().resource_mut::<Time<Virtual>>();
        if pause {
            clock.pause();
        } else {
            clock.unpause();
        }
        app.insert_resource(TimeUpdateStrategy::ManualDuration(dt * steps))
            .update();
        assert_eq!(app.world().resource::<RuleTick>().0, tick);
        assert_eq!(app.world().get::<ExactHealth>(e).unwrap().current, hp);
    }
}

#[test]
fn eligibility_is_reset_by_removal_and_entity_reuse() {
    let mut app = simulation(2);
    let starving = Hunger::new(0, 10).unwrap();
    let first = app.world_mut().spawn((StableEntityId(1), starving)).id();
    advance(&mut app);
    app.world_mut()
        .entity_mut(first)
        .insert(ExactHealth::full(3));
    advance(&mut app);
    advance(&mut app);
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);
    app.world_mut().entity_mut(first).remove::<Hunger>();
    advance(&mut app);
    app.world_mut().entity_mut(first).insert(starving);
    advance(&mut app);
    app.world_mut().despawn(first);
    let second = app
        .world_mut()
        .spawn((StableEntityId(2), ExactHealth::full(3), starving))
        .id();
    for hp in [3, 3, 2] {
        advance(&mut app);
        assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, hp);
    }
}

#[test]
fn overflow_locks_the_world_before_damage() {
    for start in [u64::MAX, u64::MAX - 1] {
        let mut app = simulation(2);
        app.insert_resource(RuleTick(start));
        let e = app
            .world_mut()
            .spawn((
                StableEntityId(1),
                ExactHealth::full(3),
                Hunger::new(0, 10).unwrap(),
            ))
            .id();
        app.world_mut().run_schedule(FixedUpdate);
        assert!(app.world().resource::<RuleFault>().0.is_some());
        assert_eq!(app.world().resource::<RuleTick>().0, u64::MAX);
        assert_eq!(app.world().get::<ExactHealth>(e).unwrap().current, 3);
        assert!(RuleCheckpoint::freeze(app.world_mut()).is_err());
    }
}

#[test]
fn r04_missing_health_does_not_tick_and_timer_starts_when_health_is_added() {
    let mut app = simulation(2);
    let entity = app
        .world_mut()
        .spawn((StableEntityId(1), Hunger::new(0, 10).unwrap()))
        .id();
    for _ in 0..5 {
        advance(&mut app);
    }
    assert_eq!(app.world().resource::<RuleTick>().0, 5);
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
    advance(&mut app); // tick 6：补齐生命后才开始计时，截止 tick 8
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 3);
    advance(&mut app); // tick 7
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 3);
    assert!(app
        .world_mut()
        .resource_mut::<Messages<DamageEvent>>()
        .drain()
        .next()
        .is_none());
    advance(&mut app); // tick 8：到期扣 1
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 2);
}

#[test]
fn r05_removed_and_despawned_timers_do_not_leak_to_new_entities() {
    let mut app = simulation(5);
    let starving = Hunger::new(0, 10).unwrap();
    let first = app
        .world_mut()
        .spawn((StableEntityId(1), ExactHealth::full(3), starving))
        .id();
    advance(&mut app); // tick 1，截止 tick 6
    app.world_mut().entity_mut(first).remove::<Hunger>();
    for _ in 0..5 {
        advance(&mut app); // tick 2..=6：原截止步不得伤害
    }
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);

    app.world_mut().entity_mut(first).insert(starving);
    advance(&mut app); // tick 7 重新开始计时，截止 tick 12
    for _ in 0..4 {
        advance(&mut app); // tick 8..=11
        assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 3);
    }
    advance(&mut app); // tick 12 扣血
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 2);

    app.world_mut().despawn(first);
    advance(&mut app); // tick 13：观察移除并清空原索引
                       // 原索引必须随销毁清空，否则检查点采集会报未观察到的规则主体移除。
    RuleCheckpoint::freeze(app.world_mut()).expect("despawned subject timer must be cleared");

    let second = app
        .world_mut()
        .spawn((StableEntityId(2), ExactHealth::full(3), starving))
        .id();
    advance(&mut app); // tick 14，新实体从此刻开始计时，截止 tick 19
    for _ in 0..4 {
        advance(&mut app); // tick 15..=18：旧截止 tick 17 不得触发
        assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 3);
    }
    assert_eq!(app.world().resource::<RuleTick>().0, 18);
    advance(&mut app); // tick 19 新实体自己的到期
    assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 2);
}

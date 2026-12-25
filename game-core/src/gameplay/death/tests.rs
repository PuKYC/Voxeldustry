use super::*;
use crate::{actor::ActorArchetype, gameplay::GameplayPlugin};
use bevy::ecs::message::MessageCursor;
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorOrder},
    identity::StableEntityId,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, GameplayPlugin, DeathPlugin));
    app
}

fn player(app: &mut App) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id(ActorArchetype::Player.name())
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut()
        .entity_mut(entity)
        .insert((StableEntityId(42), ExactHealth::full(2)));
    entity
}

fn lethal_damage(app: &mut App, entity: Entity) {
    for _ in 0..2 {
        app.world_mut()
            .write_message(DamageEvent { entity, amount: 1 });
    }
}

#[derive(Default)]
struct Trace {
    deaths: MessageCursor<EventDeath>,
    actors: MessageCursor<ActorMessage>,
}

impl Trace {
    fn step(&mut self, app: &mut App, deaths: &[Entity], die: &[Entity], count: u32) {
        app.world_mut().run_schedule(FixedUpdate);
        let world = app.world();
        let facts: Vec<_> = self
            .deaths
            .read(world.resource())
            .map(|e| e.entity)
            .collect();
        let requests: Vec<_> = self
            .actors
            .read(world.resource())
            .filter(|m| matches!(m.event, ActorEvent::Die))
            .map(|m| m.target)
            .collect();
        assert_eq!(facts, deaths);
        assert_eq!(requests, die);
        assert_eq!(world.resource::<Deaths>().count, count);
    }
}

#[test]
fn death_requests_once_then_waits_for_actor() {
    let mut app = app();
    let entity = player(&mut app);
    lethal_damage(&mut app, entity);
    let mut trace = Trace::default();
    trace.step(&mut app, &[entity], &[entity], 0);
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 0);
    assert!(app.world().get::<PendingDespawn>(entity).is_some());
    trace.step(&mut app, &[], &[], 1);
    assert!(app.world().get_entity(entity).is_err());
    trace.step(&mut app, &[], &[], 1);
}

#[test]
fn ordinary_entity_is_removed_immediately() {
    let mut app = app();
    let entity = app
        .world_mut()
        .spawn((StableEntityId(42), ExactHealth::full(2)))
        .id();
    lethal_damage(&mut app, entity);
    assert_immediate_death(&mut app, entity);
}

fn assert_immediate_death(app: &mut App, entity: Entity) {
    let mut trace = Trace::default();
    trace.step(app, &[entity], &[], 1);
    assert!(app.world().get_entity(entity).is_err());
    trace.step(app, &[], &[], 1);
}

#[test]
fn local_entity_without_stable_id_or_runtime() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, super::super::EngineSetPlugin, DeathPlugin));
    let entity = app.world_mut().spawn(ExactHealth::full(2)).id();
    lethal_damage(&mut app, entity);
    let mut trace = Trace::default();
    trace.step(&mut app, &[entity], &[], 1);
    assert!(app.world().get_entity(entity).is_err());
    trace.step(&mut app, &[], &[], 1);
}

#[test]
fn already_dead_actor_is_removed_immediately() {
    let mut app = app();
    let entity = player(&mut app);
    app.world_mut().write_message(ActorMessage {
        target: entity,
        order: ActorOrder {
            producer: u32::MAX,
            sequence: 1,
        },
        event: ActorEvent::Die,
    });
    app.world_mut().run_schedule(FixedUpdate);
    let world = app.world();
    assert!(world
        .get::<ActorInstance>(entity)
        .unwrap()
        .is_dead(world.resource()));
    app.world_mut()
        .resource_mut::<Messages<ActorMessage>>()
        .clear();
    lethal_damage(&mut app, entity);
    assert_immediate_death(&mut app, entity);
}

#[test]
fn faulted_actor_is_removed_immediately() {
    let mut app = app();
    let entity = player(&mut app);
    // 上游 discard 钩子会隔离被取出的实例。
    let mut target = app.world_mut().entity_mut(entity);
    let actor = target.take::<ActorInstance>().unwrap();
    assert!(actor.fault().is_some());
    target.insert(actor);
    lethal_damage(&mut app, entity);
    assert_immediate_death(&mut app, entity);
}

#[test]
fn pending_death_finishes_when_actor_is_removed() {
    let mut app = app();
    let entity = player(&mut app);
    lethal_damage(&mut app, entity);
    let mut trace = Trace::default();
    trace.step(&mut app, &[entity], &[entity], 0);
    app.world_mut().entity_mut(entity).remove::<ActorInstance>();
    trace.step(&mut app, &[], &[], 1);
    assert!(app.world().get_entity(entity).is_err());
}

#[test]
fn commit_orders_deduplicates_and_skips_stale_targets() {
    let mut app = app();
    let a = app.world_mut().spawn(StableEntityId(2)).id();
    let b = app.world_mut().spawn(StableEntityId(1)).id();
    let stale = app.world_mut().spawn_empty().id();
    app.world_mut().despawn(stale);
    for entity in [a, stale, b, a, b] {
        app.world_mut().write_message(DeathRequest(entity));
    }
    let mut trace = Trace::default();
    trace.step(&mut app, &[b, a], &[], 2);
    trace.step(&mut app, &[], &[], 2);
}

#[test]
fn jsonc_and_legacy_match_on_the_same_post_combat_values() {
    // 同一结算结果分别交给两个判定器；每个 World 只有一个发布者。
    for rules in [false, true] {
        let mut app = App::new();
        if rules {
            app.insert_resource(crate::rules::PreparedRules::builtin(false).unwrap());
        }
        app.add_plugins((MinimalPlugins, GameplayPlugin, DeathPlugin));
        if !rules {
            // PR02 对照：只读取本步结算值，不把影子判定写回消息队列。
            let program = crate::rules::source::builtin(false).unwrap();
            let threshold = program
                .rules()
                .iter()
                .find(|r| r.id == "core:death")
                .unwrap()
                .when
                .lte;
            app.add_systems(
                FixedUpdate,
                (move |health: Query<(&StableEntityId, &ExactHealth), Changed<ExactHealth>>,
                       ids: Query<&StableEntityId>,
                       mut facts: MessageReader<EventDeath>| {
                    let mut expected: Vec<_> = health
                        .iter()
                        .filter(|(_, hp)| hp.current <= threshold)
                        .map(|(id, _)| id.0)
                        .collect();
                    expected.sort_unstable();
                    let actual: Vec<_> = facts
                        .read()
                        .map(|fact| ids.get(fact.entity).unwrap().0)
                        .collect();
                    assert_eq!(actual, expected);
                })
                .after(commit_death_requests)
                .before(finish_pending_deaths),
            );
        }
        let [positive, zero, negative, damaged] =
            [(4, 1), (3, 0), (2, -1), (1, 2)].map(|(id, current)| {
                app.world_mut()
                    .spawn((StableEntityId(id), ExactHealth { current, max: 2 }))
                    .id()
            });
        lethal_damage(&mut app, damaged);
        let mut trace = Trace::default();
        trace.step(&mut app, &[damaged, negative, zero], &[], 3);
        assert_eq!(app.world().get::<ExactHealth>(positive).unwrap().current, 1);
        trace.step(&mut app, &[], &[], 3);
    }
}

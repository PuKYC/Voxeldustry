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
    // 旧判定只看运行时是否存在，即使目标无法响应也会发 Die。
    trace.step(app, &[entity], &[entity], 1);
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
fn legacy_pending_death_stalls_when_actor_is_removed() {
    let mut app = app();
    let entity = player(&mut app);
    lethal_damage(&mut app, entity);
    let mut trace = Trace::default();
    trace.step(&mut app, &[entity], &[entity], 0);
    app.world_mut().entity_mut(entity).remove::<ActorInstance>();
    trace.step(&mut app, &[], &[], 0);
    assert!(app.world().get::<PendingDespawn>(entity).is_some());
}

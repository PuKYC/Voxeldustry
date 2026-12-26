use super::*;
use crate::{
    gameplay::{DeathPlugin, GameplayPlugin},
    rules::{
        source::{rules_checksum_v1, with_options, Options},
        Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleMetrics,
    },
};
use game_engine::{actor::spawn_actor, rules::Attribute};

fn app() -> App {
    let program = with_options(
        &[],
        Options {
            survival: Some(true),
            interval_ticks: Some(1),
            damage_amount: Some(1),
        },
    )
    .unwrap()
    .program;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(PreparedRules::new(program, true))
        .add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn step(world: &mut World) {
    world.run_schedule(FixedUpdate);
    assert_eq!(world.resource::<RuleFault>().0, None);
}

fn target(world: &mut World, id: u64) -> Entity {
    world
        .spawn((
            StableEntityId(id),
            ExactHealth::full(10),
            Hunger::new(0, 10).unwrap(),
        ))
        .id()
}

#[test]
fn trace_links_damage_to_condition_then_observes_death_delivery_and_cleanup() {
    let mut app = app();
    let world = app.world_mut();
    world.insert_resource(RuleTrace::new(32, default()));
    let kind = world
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let player = spawn_actor(world, kind).unwrap();
    world.entity_mut(player).insert((
        StableEntityId(42),
        ExactHealth::full(2),
        Hunger::new(0, 10).unwrap(),
    ));
    step(world);
    world.write_message(DamageEvent {
        entity: player,
        amount: 1,
    });
    step(world);
    step(world);
    let trace = world.resource::<RuleTrace>();
    let command = trace
        .entries()
        .find_map(|entry| match entry.event {
            TraceEvent::Evaluation {
                condition:
                    Condition {
                        attribute: Attribute::Hunger,
                        lte: 0,
                    },
                value: Some(0),
                matched: true,
                due: Some(2),
                operation: Some((0, Action::Damage { amount: 1 }, message)),
                ..
            } if entry.tick == 2 && entry.rule.as_deref() == Some("core:starvation") => {
                Some(message)
            }
            _ => None,
        })
        .unwrap();
    let sources: Vec<_> = trace
        .entries()
        .filter_map(|entry| match entry.event {
            TraceEvent::Combat {
                message,
                amount: 1,
                before: 2,
                after: Some(0),
            } => Some((message, entry.rule.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].1, None);
    assert_eq!(sources[1], (command, Some("core:starvation")));
    assert!(trace.entries().any(|entry| entry.tick == 2
        && matches!(
            entry.event,
            TraceEvent::DeathAccepted {
                delivery_due: Some(3)
            }
        )));
    assert!(trace
        .entries()
        .any(|entry| entry.tick == 3 && entry.event == TraceEvent::ActorDieSent));
    assert!(trace
        .entries()
        .any(|entry| entry.tick == 3 && entry.event == TraceEvent::Despawned));
    assert!(world.get_entity(player).is_err());
}

#[test]
fn combat_only_filter_keeps_source_and_evicts_oldest_without_affecting_state() {
    let mut plain = app();
    let mut traced = app();
    let filter = TraceFilter {
        subject: Some(TraceSubject::Stable(42)),
        rule: Some("core:starvation".into()),
        phase: Some(TracePhase::Combat),
    };
    assert!(!plain.world().contains_resource::<RuleTrace>());
    traced.insert_resource(RuleTrace::new(2, filter.clone()));
    for app in [&mut plain, &mut traced] {
        target(app.world_mut(), 42);
        target(app.world_mut(), 43);
    }
    for _ in 1..=5 {
        step(plain.world_mut());
        step(traced.world_mut());
        assert_eq!(
            rules_checksum_v1(plain.world_mut()),
            rules_checksum_v1(traced.world_mut())
        );
        assert_eq!(
            plain.world().resource::<RuleMetrics>(),
            traced.world().resource::<RuleMetrics>()
        );
    }
    assert_eq!(
        RuleCheckpoint::freeze(plain.world_mut()).unwrap(),
        RuleCheckpoint::freeze(traced.world_mut()).unwrap()
    );
    let trace = traced.world().resource::<RuleTrace>();
    assert!(trace.entries().all(|entry| filter.matches(entry)));
    assert_eq!(
        trace.entries().map(|entry| entry.tick).collect::<Vec<_>>(),
        [4, 5]
    );
    let metrics = traced.world().resource::<RuleMetrics>();
    assert_eq!(
        (metrics.due, metrics.commands, metrics.committed),
        (2, 2, 2)
    );
}

#[test]
fn enabling_trace_mid_session_does_not_replay_old_messages() {
    let mut app = app();
    let world = app.world_mut();
    let entity = target(world, 42);
    world.get_mut::<Hunger>(entity).unwrap().set_current(1);
    world.write_message(DamageEvent { entity, amount: 1 });
    step(world);
    world.insert_resource(RuleTrace::new(8, default()));
    step(world);
    assert!(!world
        .resource::<RuleTrace>()
        .entries()
        .any(|e| e.phase == TracePhase::Combat));
    world.insert_resource(RuleTrace::new(0, default()));
    world.write_message(DamageEvent { entity, amount: 2 });
    step(world);
    assert_eq!(world.resource::<RuleTrace>().entries().len(), 0);
    assert_eq!(world.get::<ExactHealth>(entity).unwrap().current, 7);
}

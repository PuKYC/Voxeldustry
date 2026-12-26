use super::*;
use crate::{
    gameplay::{DeathPlugin, GameplayPlugin},
    rules::{
        source::{rules_checksum_v1, with_options, Options},
        Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleMetrics, RuleTick,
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

fn step_synced(world: &mut World) {
    world.run_schedule(FixedUpdate);
    world.run_schedule(Last);
    assert_eq!(world.resource::<RuleFault>().0, None);
}

#[test]
fn handle_default_off_never_inserts_trace_or_records() {
    let mut app = app();
    let handle = RuleTraceHandle::default();
    app.world_mut().insert_resource(handle.clone());
    target(app.world_mut(), 42);
    target(app.world_mut(), 43);
    for _ in 0..4 {
        step_synced(app.world_mut());
    }
    assert!(!app.world().contains_resource::<RuleTrace>());
    let snapshot = handle.snapshot();
    assert!(!snapshot.enabled);
    assert!(snapshot.entries.is_empty());
    assert_eq!(snapshot.latest_tick, None);
    assert_eq!(handle.config(), RuleTraceConfig::default());
}

#[test]
fn handle_enable_records_filtered_entries_and_publishes_snapshot() {
    let mut app = app();
    let handle = RuleTraceHandle::default();
    app.world_mut().insert_resource(handle.clone());
    target(app.world_mut(), 42);
    target(app.world_mut(), 43);
    let filter = TraceFilter {
        subject: Some(TraceSubject::Stable(42)),
        rule: Some("core:starvation".into()),
        phase: Some(TracePhase::PreCombat),
    };
    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 8,
        filter: filter.clone(),
    });
    // 首次同步在 Last 安装 RuleTrace，因此下一个固定步才开始记录。
    step_synced(app.world_mut());
    assert!(app.world().contains_resource::<RuleTrace>());
    assert!(handle.snapshot().entries.is_empty());
    for _ in 0..3 {
        step_synced(app.world_mut());
    }
    let snapshot = handle.snapshot();
    assert!(snapshot.enabled);
    assert_eq!(snapshot.limit, 8);
    assert_eq!(snapshot.filter, filter);
    assert!(!snapshot.entries.is_empty());
    assert!(snapshot.entries.iter().all(|entry| filter.matches(entry)));
    let world_entries: Vec<_> = app
        .world()
        .resource::<RuleTrace>()
        .entries()
        .cloned()
        .collect();
    assert_eq!(snapshot.entries, world_entries);
    assert_eq!(
        snapshot.latest_tick,
        Some(app.world().resource::<RuleTick>().0)
    );
}

#[test]
fn handle_filter_and_limit_updates_keep_entries_until_shrunk_or_disabled() {
    let mut app = app();
    let handle = RuleTraceHandle::default();
    app.world_mut().insert_resource(handle.clone());
    target(app.world_mut(), 42);
    target(app.world_mut(), 43);
    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 16,
        filter: TraceFilter::default(),
    });
    for _ in 0..3 {
        step_synced(app.world_mut());
    }
    let before = handle.snapshot();
    assert!(before.entries.len() >= 2);

    let filter = TraceFilter {
        subject: Some(TraceSubject::Stable(42)),
        rule: Some("core:starvation".into()),
        phase: Some(TracePhase::PreCombat),
    };
    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 16,
        filter: filter.clone(),
    });
    app.world_mut().run_schedule(Last);
    let after_change = handle.snapshot();
    assert_eq!(after_change.filter, filter);
    assert_eq!(after_change.entries, before.entries);
    assert_eq!(
        app.world().resource::<RuleTrace>().entries().len(),
        before.entries.len()
    );

    for _ in 0..3 {
        step_synced(app.world_mut());
    }
    let grown = handle.snapshot();
    assert!(grown.entries.len() > before.entries.len());
    assert_eq!(&grown.entries[..before.entries.len()], &before.entries[..]);
    assert!(grown.entries[before.entries.len()..]
        .iter()
        .all(|entry| filter.matches(entry)));

    let newest = grown.entries.last().unwrap().clone();
    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 1,
        filter,
    });
    app.world_mut().run_schedule(Last);
    let shrunk = handle.snapshot();
    assert_eq!(shrunk.limit, 1);
    assert_eq!(shrunk.entries, vec![newest]);

    handle.set_config(RuleTraceConfig::default());
    assert!(!handle.snapshot().enabled);
    assert!(handle.snapshot().entries.is_empty());
    app.world_mut().run_schedule(Last);
    assert!(!app.world().contains_resource::<RuleTrace>());
    let closed = handle.snapshot();
    assert!(!closed.enabled);
    assert!(closed.entries.is_empty());
    assert_eq!(closed.latest_tick, None);
}

#[test]
fn handle_enabling_mid_session_does_not_replay_old_messages() {
    let mut app = app();
    let handle = RuleTraceHandle::default();
    app.world_mut().insert_resource(handle.clone());
    let world = app.world_mut();
    let entity = target(world, 42);
    world.get_mut::<Hunger>(entity).unwrap().set_current(1);
    world.write_message(DamageEvent { entity, amount: 1 });
    step_synced(world);
    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 8,
        filter: TraceFilter::default(),
    });
    world.run_schedule(Last);
    step_synced(world);
    assert!(!world
        .resource::<RuleTrace>()
        .entries()
        .any(|entry| entry.phase == TracePhase::Combat));
}

#[test]
fn handle_enable_and_disable_do_not_change_checksum_or_checkpoint() {
    let mut plain = app();
    let mut traced = app();
    let handle = RuleTraceHandle::default();
    traced.world_mut().insert_resource(handle.clone());
    for app in [&mut plain, &mut traced] {
        target(app.world_mut(), 42);
        target(app.world_mut(), 43);
    }
    for _ in 0..3 {
        step_synced(plain.world_mut());
        step_synced(traced.world_mut());
        assert_eq!(
            rules_checksum_v1(plain.world_mut()),
            rules_checksum_v1(traced.world_mut())
        );
        assert_eq!(
            plain.world().resource::<RuleMetrics>(),
            traced.world().resource::<RuleMetrics>()
        );
    }
    assert!(!traced.world().contains_resource::<RuleTrace>());

    handle.set_config(RuleTraceConfig {
        enabled: true,
        limit: 8,
        filter: TraceFilter {
            subject: Some(TraceSubject::Stable(42)),
            rule: Some("core:starvation".into()),
            phase: Some(TracePhase::Combat),
        },
    });
    for _ in 0..4 {
        step_synced(plain.world_mut());
        step_synced(traced.world_mut());
        assert_eq!(
            rules_checksum_v1(plain.world_mut()),
            rules_checksum_v1(traced.world_mut())
        );
        assert_eq!(
            plain.world().resource::<RuleMetrics>(),
            traced.world().resource::<RuleMetrics>()
        );
    }
    assert!(traced.world().contains_resource::<RuleTrace>());
    assert!(!handle.snapshot().entries.is_empty());
    assert_eq!(
        RuleCheckpoint::freeze(plain.world_mut()).unwrap(),
        RuleCheckpoint::freeze(traced.world_mut()).unwrap()
    );

    handle.set_config(RuleTraceConfig::default());
    for _ in 0..2 {
        step_synced(plain.world_mut());
        step_synced(traced.world_mut());
        assert_eq!(
            rules_checksum_v1(plain.world_mut()),
            rules_checksum_v1(traced.world_mut())
        );
        assert_eq!(
            plain.world().resource::<RuleMetrics>(),
            traced.world().resource::<RuleMetrics>()
        );
    }
    assert!(!traced.world().contains_resource::<RuleTrace>());
    assert_eq!(
        RuleCheckpoint::freeze(plain.world_mut()).unwrap(),
        RuleCheckpoint::freeze(traced.world_mut()).unwrap()
    );
}

#[test]
fn handle_clamps_limit_to_max_entries() {
    let handle = RuleTraceHandle::default();
    handle.set_config(RuleTraceConfig {
        enabled: false,
        limit: usize::MAX,
        filter: TraceFilter::default(),
    });
    assert_eq!(handle.config().limit, RuleTraceHandle::MAX_ENTRIES);
    assert_eq!(handle.snapshot().limit, RuleTraceHandle::MAX_ENTRIES);
}

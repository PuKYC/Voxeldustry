mod performance;

use super::*;
use crate::{
    actor::ActorArchetype,
    gameplay::{
        death::{DamageEvent, Deaths, EventDeath, PendingDespawn},
        DeathPlugin, GameplayPlugin,
    },
    privacy::ExactHealth,
};
use game_engine::{
    actor::{spawn_actor, ActorRuntime},
    identity::StableEntityId,
};

fn app(prepared: Option<PreparedRules>, role: SimulationRole) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).insert_resource(role);
    if let Some(rules) = prepared {
        app.insert_resource(rules);
    }
    app.add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn step(app: &mut App, n: usize) {
    for _ in 0..n {
        app.world_mut().run_schedule(FixedUpdate);
        if let Some(fault) = app.world().get_resource::<RuleFault>() {
            assert_eq!(fault.0, None);
        }
    }
}

fn player(app: &mut App) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id(ActorArchetype::Player.name())
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(42),
        ExactHealth::full(2),
        Hunger::new(1, 10).unwrap(),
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
fn builder_restores_saved_definition_and_rejects_an_override() {
    use crate::app::CoreGameBuilder;
    let builder = || CoreGameBuilder::default().profile(&["death"]);
    let mut live = App::new();
    live.add_plugins(MinimalPlugins);
    builder()
        .offline_rules(true)
        .prepare()
        .unwrap()
        .install(&mut live);
    let actor = player(&mut live);
    hungry(&mut live, actor, 0);
    step(&mut live, 60);
    let archive = RuleCheckpoint::freeze(live.world_mut()).unwrap();
    assert!(builder()
        .offline_rules(false)
        .restore_simulation(&archive)
        .is_err());
    let mut replay = builder().restore_simulation(&archive).unwrap();
    step(&mut replay, 1);
    step(&mut live, 1);
    assert_eq!(health(&live, actor), 1);
    assert_eq!(
        source::rules_checksum_v1(live.world_mut()),
        source::rules_checksum_v1(replay.world_mut())
    );
}

#[test]
fn disk_restore_reuses_host_shells_and_restores_player_without_replaying_input() {
    use crate::gameplay::{Facing, Velocity};
    use crate::input::{
        control::{ControlledBy, InputSourceId, LocalPlayer},
        snapshot::PlayerInput,
    };
    let rules = PreparedRules::builtin(true).unwrap();
    let mut live = app(Some(rules.clone()), SimulationRole::OfflineAuthority);
    let entity = player(&mut live);
    let pose = Transform::from_xyz(11., 5., 2.);
    live.world_mut().entity_mut(entity).insert((
        pose,
        Velocity { linear: Vec3::X },
        Facing {
            yaw: 0.3,
            pitch: 0.1,
        },
        LocalPlayer,
        ControlledBy {
            source: InputSourceId(17),
        },
        PlayerInput::NONE,
    ));
    step(&mut live, 1);
    live.world_mut()
        .get_mut::<PlayerInput>(entity)
        .unwrap()
        .pressed = crate::input::jump_mask();
    let data = RuleCheckpoint::freeze(live.world_mut()).unwrap();
    let mut replay = app(Some(rules), SimulationRole::OfflineAuthority);
    let world = replay.world_mut();
    world.spawn_empty();
    let target = world.spawn(StableEntityId(42)).id();
    RuleCheckpoint::restore_frozen(&data, world).unwrap();
    assert_eq!(world.query::<&StableEntityId>().iter(world).count(), 1);
    assert_eq!(world.get::<Transform>(target), Some(&pose));
    assert_eq!(world.get::<Velocity>(target).unwrap().linear, Vec3::X);
    assert_eq!(world.get::<Facing>(target).unwrap().yaw, 0.3);
    assert_eq!(world.get::<PlayerInput>(target), Some(&PlayerInput::NONE));
    assert_eq!(
        world.get::<ControlledBy>(target).unwrap().source,
        InputSourceId(17)
    );
    assert!(world.get::<LocalPlayer>(target).is_some());
}

#[test]
fn disk_subjects_ignore_local_spawn_order() {
    let freeze = |ids: [u64; 2]| {
        let mut live = app(
            Some(PreparedRules::builtin(true).unwrap()),
            SimulationRole::OfflineAuthority,
        );
        for id in ids {
            live.world_mut().spawn((
                StableEntityId(id),
                ExactHealth::full(3),
                Hunger::new(0, 10).unwrap(),
            ));
        }
        step(&mut live, 1);
        RuleCheckpoint::freeze(live.world_mut()).unwrap()
    };
    assert_eq!(freeze([1, 2]), freeze([2, 1]));
}

#[test]
fn disk_restore_preserves_actor_order_with_descending_stable_ids() {
    let make = || {
        app(
            Some(PreparedRules::builtin(true).unwrap()),
            SimulationRole::OfflineAuthority,
        )
    };
    let mut live = make();
    player(&mut live);
    let second = player(&mut live);
    live.world_mut()
        .entity_mut(second)
        .insert(StableEntityId(1));
    step(&mut live, 1);
    let data = RuleCheckpoint::freeze(live.world_mut()).unwrap();
    let mut replay = make();
    RuleCheckpoint::restore_frozen(&data, replay.world_mut()).unwrap();
    assert_eq!(RuleCheckpoint::freeze(replay.world_mut()).unwrap(), data);
}

#[test]
fn v3_disk_replay_uses_the_saved_graph_and_delivery_state() {
    use game_engine::save::{
        read_world_meta_with_frozen, write_world_meta_with_frozen, SavePaths, WorldMeta,
    };
    let dir = std::env::temp_dir().join(format!(
        "voxeldustry-rules-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&dir).unwrap();
    let paths = SavePaths::new(&dir);
    let mut live = app(
        Some(PreparedRules::builtin(true).unwrap()),
        SimulationRole::OfflineAuthority,
    );
    let entity = player(&mut live);
    step(&mut live, 99);
    hungry(&mut live, entity, 0);
    step(&mut live, 60);
    for cut in [159, 190, 220] {
        let now = live.world().resource::<RuleTick>().0;
        step(&mut live, (cut - now) as usize);
        let frozen = RuleCheckpoint::freeze(live.world_mut()).unwrap();
        let meta = WorldMeta {
            world_tick: cut,
            next_stable_entity_id: 43,
            ..default()
        };
        write_world_meta_with_frozen(&paths, &meta, Some(&frozen)).unwrap();
        let (_, Some(data)) = read_world_meta_with_frozen(&paths).unwrap().unwrap() else {
            panic!("missing v3")
        };
        assert_eq!(frozen, data);
        let (rules, dt) = RuleCheckpoint::prepare_frozen(&data).unwrap();
        let mut replay = app(Some(rules), SimulationRole::OfflineAuthority);
        replay.insert_resource(Time::<Fixed>::from_duration(dt));
        RuleCheckpoint::restore_frozen(&data, replay.world_mut()).unwrap();
        assert_eq!(
            source::rules_checksum_v1(live.world_mut()),
            source::rules_checksum_v1(replay.world_mut())
        );
        step(&mut replay, (221 - cut) as usize);
        assert_eq!(replay.world().resource::<Deaths>().count, 1);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fresh_world_continues_before_damage_between_hits_and_after_death_request() {
    let rules = PreparedRules::builtin(true).unwrap();
    for cut in [159, 190, 220] {
        let mut original = app(Some(rules.clone()), SimulationRole::OfflineAuthority);
        let e = player(&mut original);
        step(&mut original, 99);
        hungry(&mut original, e, 0);
        step(&mut original, cut - 99);
        let checkpoint = RuleCheckpoint::capture(original.world_mut()).unwrap();
        let mut restored = app(Some(rules.clone()), SimulationRole::OfflineAuthority);
        // 改变局部 Entity 编号，验证所有引用均已重映射。
        restored.world_mut().spawn_empty();
        checkpoint.restore(restored.world_mut()).unwrap();
        for tick in cut..=222 {
            assert_eq!(
                source::rules_checksum_v1(original.world_mut()),
                source::rules_checksum_v1(restored.world_mut()),
                "cut={cut}, tick={tick}"
            );
            step(&mut original, 1);
            step(&mut restored, 1);
        }
        assert_eq!(restored.world().resource::<Deaths>().count, 1);
    }
}

#[test]
fn timeline_100_160_220_221() {
    let mut app = app(
        Some(PreparedRules::builtin(true).unwrap()),
        SimulationRole::OfflineAuthority,
    );
    let e = player(&mut app);
    step(&mut app, 99);
    hungry(&mut app, e, 0);
    step(&mut app, 60);
    assert_eq!(health(&app, e), 2);
    hungry(&mut app, e, 0);
    step(&mut app, 1);
    assert_eq!(health(&app, e), 1);
    step(&mut app, 60);
    assert_eq!(health(&app, e), 0);
    assert_eq!(app.world().resource::<RuleTick>().0, 220);
    assert!(app.world().get::<PendingDespawn>(e).is_some());
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    assert!(app.world().resource::<runtime::State>().active.is_empty());
    step(&mut app, 1);
    assert!(app.world().get_entity(e).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
}

#[test]
fn cancel_on_due_tick_and_reenter_with_custom_interval() {
    let program = source::with_options(
        &[],
        source::Options {
            survival: Some(true),
            interval_ticks: Some(30),
            damage_amount: None,
        },
    )
    .unwrap()
    .program;
    let mut app = app(
        Some(PreparedRules::new(program, true)),
        SimulationRole::OfflineAuthority,
    );
    let e = player(&mut app);
    hungry(&mut app, e, 0);
    step(&mut app, 30);
    hungry(&mut app, e, 1);
    step(&mut app, 1);
    assert_eq!(health(&app, e), 2);
    hungry(&mut app, e, 0);
    step(&mut app, 30);
    assert_eq!(health(&app, e), 2);
    step(&mut app, 1);
    assert_eq!(health(&app, e), 1);
    app.world_mut().entity_mut(e).remove::<Hunger>();
    step(&mut app, 30);
    assert_eq!(health(&app, e), 1);
}

#[test]
fn identity_faults_stop_the_phase_before_damage_and_block_checkpoints() {
    for role in [
        SimulationRole::OfflineAuthority,
        SimulationRole::ServerAuthority,
    ] {
        let mut sim = app(Some(PreparedRules::builtin(true).unwrap()), role);
        sim.world_mut()
            .spawn((StableEntityId(7), ExactHealth::full(2)));
        step(&mut sim, 1);
        let target = sim.world_mut().spawn(ExactHealth::full(2)).id();
        if role == SimulationRole::OfflineAuthority {
            sim.world_mut().entity_mut(target).insert(StableEntityId(7));
        }
        sim.world_mut().write_message(DamageEvent {
            entity: target,
            amount: 1,
        });
        sim.world_mut().run_schedule(FixedUpdate);
        assert!(sim.world().resource::<RuleFault>().0.is_some());
        assert_eq!(health(&sim, target), 2);
        assert!(RuleCheckpoint::freeze(sim.world_mut()).is_err());
        sim.world_mut().run_schedule(FixedUpdate);
        assert_eq!(sim.world().resource::<RuleTick>().0, 2);
    }
}

#[test]
fn replica_and_read_only_skip_default_and_survival_damage() {
    for role in [SimulationRole::ClientReplica, SimulationRole::ReadOnly] {
        for prepared in [None, Some(PreparedRules::builtin(true).unwrap())] {
            let mut app = app(prepared, role);
            let entity = app.world_mut().spawn(ExactHealth::full(1)).id();
            app.world_mut()
                .write_message(DamageEvent { entity, amount: 2 });
            step(&mut app, 2);
            assert_eq!(health(&app, entity), 1);
            assert!(app
                .world()
                .get_resource::<RuleTick>()
                .is_none_or(|t| t.0 == 0));
        }
    }
}

fn death_trace(prepared: Option<PreparedRules>) -> Vec<u64> {
    let mut app = app(prepared, SimulationRole::OfflineAuthority);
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
    step(&mut app, 2);
    assert_eq!(app.world().resource::<Deaths>().count, 3);
    let events = app.world().resource::<Messages<EventDeath>>();
    events
        .get_cursor()
        .read(events)
        .map(|event| ids[&event.entity])
        .collect()
}

#[test]
fn default_and_frozen_death_preserve_the_baseline_trace() {
    let default_trace = death_trace(None);
    assert_eq!(default_trace, [4, 7, 8]);
    assert_eq!(
        death_trace(Some(PreparedRules::builtin(false).unwrap())),
        default_trace
    );
}

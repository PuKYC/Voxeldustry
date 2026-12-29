use super::*;
use crate::world::ModuleRole;
use crate::{
    app::CoreGame,
    gameplay::death::{DamageEvent, Deaths},
    rules::{Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleSaveSession, RuleTick},
};
use bevy::{state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::test_app::{ServerTestAppExt, TestClientEntity};
use game_engine::backend::GameModule;
use std::time::Duration;

fn endpoint(role: impl Plugin, rules: Option<PreparedRules>) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ))
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        20,
    )));
    if let Some(rules) = rules {
        app.insert_resource(rules);
    }
    CoreGame.build(&mut app);
    app.add_plugins(role).finish();
    app.cleanup();
    app
}

#[test]
fn incompatible_or_absent_definitions_are_rejected_before_authorization() {
    use crate::rules::source::{with_options, Options};
    let mut server = endpoint(
        CoreNetServerPlugin,
        Some(PreparedRules::builtin(false).unwrap()),
    );
    let other = with_options(
        &[],
        Options {
            survival: Some(false),
            interval_ticks: Some(37),
            ..default()
        },
    )
    .unwrap();
    for rules in [None, Some(PreparedRules::new(other.program, false))] {
        let mut client = endpoint(CoreNetClientPlugin, rules);
        server.connect_client(&mut client);
        let connection = **client.world().resource::<TestClientEntity>();
        assert!(server.world().get::<AuthorizedClient>(connection).is_none());
        assert!(server
            .world()
            .resource::<Messages<DisconnectRequest>>()
            .iter_current_update_messages()
            .any(|request| request.client == connection));
        server.disconnect_client(&mut client);
    }
}

#[test]
#[should_panic(expected = "network survival requires a verified RuleRoom")]
fn refuses_network_survival() {
    let _ = endpoint(
        CoreNetServerPlugin,
        Some(PreparedRules::builtin(true).unwrap()),
    );
}

fn room_candidate(hz: f64) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ))
    .insert_resource(Time::<Fixed>::from_hz(hz))
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        20,
    )));
    crate::app::CoreGameBuilder::default()
        .offline_rules(true)
        .prepare()
        .unwrap()
        .install(&mut app);
    app
}

#[test]
fn room_public_plan_binds_without_planning_or_private_state() {
    use crate::app::CoreGameBuilder;
    use game_engine::rules::planner_calls_on_current_thread;
    let mut server = room_candidate(60.);
    assert!(server.world().get_resource::<SimulationRole>().is_none());
    let room = RuleRoom::host(&mut server).unwrap();
    assert_eq!(
        *server.world().resource::<SimulationRole>(),
        SimulationRole::ServerAuthority
    );
    let original = room.public_plan(&server).unwrap();
    server.world_mut().spawn((
        StableEntityId(777),
        ExactHealth::full(12),
        Hunger::new(0, 9).unwrap(),
    ));
    assert_eq!(room.public_plan(&server).unwrap(), original);
    let before = planner_calls_on_current_thread();
    let mut damaged = original.clone();
    damaged[1].pop();
    assert!(room
        .prepare_replica(CoreGameBuilder::default(), damaged)
        .is_err());
    assert!(room
        .prepare_replica(
            CoreGameBuilder::default().profile(&["death"]),
            original.clone()
        )
        .is_err());
    assert!(room
        .prepare_replica(CoreGameBuilder::default().read_only(true), original.clone())
        .is_err());
    let candidate = room
        .prepare_replica(CoreGameBuilder::default(), original)
        .unwrap();
    assert_eq!(candidate.role(), ModuleRole::Replica);
    let mut client = App::new();
    client
        .add_plugins((
            MinimalPlugins,
            StatesPlugin,
            RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
        ))
        .insert_resource(Time::<Fixed>::from_duration(room.timestep()));
    candidate.install(&mut client);
    assert_eq!(
        *client.world().resource::<SimulationRole>(),
        SimulationRole::ClientReplica
    );
    room.join(&mut client).unwrap();
    assert_eq!(
        *client.world().resource::<SimulationRole>(),
        SimulationRole::ClientReplica
    );
    assert_eq!(planner_calls_on_current_thread(), before);
    assert_eq!(client.world().resource::<RuleTick>().0, 0);
    client.world_mut().run_schedule(FixedUpdate);
    assert_eq!(client.world().resource::<RuleTick>().0, 0);
}

#[test]
fn room_checks_saved_step_and_rejects_authority_state_before_join() {
    let mut server = room_candidate(60.);
    let saved = RuleCheckpoint::freeze(server.world_mut()).unwrap();
    server.insert_resource(RuleSaveSession(Some(saved.clone())));
    server.insert_resource(Time::<Fixed>::from_hz(30.));
    assert!(RuleRoom::host(&mut server).is_err());
    assert!(!server.is_plugin_added::<CoreNetServerPlugin>());
    server.insert_resource(Time::<Fixed>::from_hz(60.));
    let room = RuleRoom::host(&mut server).unwrap();
    let mut client = room_candidate(30.);
    assert!(room.join(&mut client).is_err());
    client.insert_resource(Time::<Fixed>::from_duration(room.timestep()));
    client.insert_resource(RuleSaveSession(Some(saved)));
    assert!(room.join(&mut client).is_err());
    client.world_mut().remove_resource::<RuleSaveSession>();
    client.world_mut().spawn(Hunger::new(1, 5).unwrap());
    assert!(room.join(&mut client).is_err());
    assert!(!client.is_plugin_added::<CoreNetClientPlugin>());
}

#[test]
fn real_rule_fault_freezes_network_tick_snapshots_and_room_plan() {
    use bevy_replicon::server::server_tick::ServerTick;

    let mut server = room_candidate(60.);
    let room = RuleRoom::host(&mut server).unwrap();
    let mut client = room_candidate(60.);
    room.join(&mut client).unwrap();
    for app in [&mut server, &mut client] {
        app.finish();
        app.cleanup();
    }
    assert!(room.public_plan(&server).is_ok());
    server.connect_client(&mut client);
    let connection = **client.world().resource::<TestClientEntity>();
    server
        .world_mut()
        .entity_mut(connection)
        .insert(PerceptionMask(1));

    let id = StableEntityId(940);
    let next_id = StableEntityId(941);
    let entity = server
        .world_mut()
        .spawn((
            Replicated,
            id,
            NetworkPlayer { client: connection },
            Transform::default(),
            CoreRequiredPerception::PUBLIC,
            ExactHealth::full(12),
            Hunger::new(4, 8).unwrap(),
        ))
        .id();
    let sync = |server: &mut App, client: &mut App| {
        server.update();
        server.exchange_with_client(client);
        client.update();
    };
    sync(&mut server, &mut client);
    let replica = {
        let world = client.world_mut();
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(entity, value)| (*value == id).then_some(entity))
            .expect("authorized snapshot replicates before fault")
    };
    assert_eq!(
        client
            .world()
            .get::<AuthoritativeSnapshot>(replica)
            .unwrap()
            .state
            .translation,
        Vec3::ZERO
    );
    assert_eq!(
        client.world().get::<ExactHealth>(replica),
        Some(&ExactHealth::full(12))
    );
    assert_eq!(
        client.world().get::<OwnerHunger>(replica),
        Some(&OwnerHunger { current: 4, max: 8 })
    );

    let tick_before = **server.world().resource::<ServerTick>();
    server.insert_resource(RuleTick(u64::MAX));
    server.world_mut().run_schedule(FixedUpdate);
    let fault = server
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("rule tick overflow must fault");
    assert!(fault.contains("overflow"), "{fault}");

    server.world_mut().entity_mut(entity).insert((
        Transform::from_xyz(50., 0., 0.),
        ExactHealth::full(1),
        Hunger::new(1, 8).unwrap(),
    ));
    server.world_mut().spawn((
        Replicated,
        next_id,
        Transform::from_xyz(9., 0., 0.),
        CoreRequiredPerception::PUBLIC,
    ));
    sync(&mut server, &mut client);

    assert_eq!(
        **server.world().resource::<ServerTick>(),
        tick_before,
        "faulted server must not advance or send another replication tick"
    );
    assert!(room.public_plan(&server).is_err());
    let world = client.world_mut();
    assert_eq!(
        world
            .get::<AuthoritativeSnapshot>(replica)
            .unwrap()
            .state
            .translation,
        Vec3::ZERO,
        "pose snapshot must remain at the last healthy step"
    );
    assert_eq!(
        world.get::<ExactHealth>(replica),
        Some(&ExactHealth::full(12))
    );
    assert_eq!(
        world.get::<OwnerHunger>(replica),
        Some(&OwnerHunger { current: 4, max: 8 }),
        "owner projection must not publish the faulted step"
    );
    assert!(world
        .query::<&StableEntityId>()
        .iter(world)
        .all(|value| *value != next_id));
}

#[test]
fn owner_snapshot_is_revoked_on_ambiguity_handoff_and_disconnect() {
    let mut server = room_candidate(60.);
    let room = RuleRoom::host(&mut server).unwrap();
    let mut first = room_candidate(60.);
    let mut second = room_candidate(60.);
    room.join(&mut first).unwrap();
    room.join(&mut second).unwrap();
    for app in [&mut server, &mut first, &mut second] {
        app.finish();
        app.cleanup();
    }
    server.connect_client(&mut first);
    server.connect_client(&mut second);
    let a = **first.world().resource::<TestClientEntity>();
    let b = **second.world().resource::<TestClientEntity>();
    let entity = server
        .world_mut()
        .spawn((
            Replicated,
            StableEntityId(120),
            Transform::default(),
            NetworkPlayer { client: a },
            Hunger::new(4, 10).unwrap(),
        ))
        .id();
    let read = |client: &mut App| {
        let world = client.world_mut();
        assert_eq!(world.query::<&Hunger>().iter(world).count(), 0);
        world
            .query::<&OwnerHunger>()
            .iter(world)
            .copied()
            .collect::<Vec<_>>()
    };
    let mut sync = |server: &mut App| {
        server.update();
        server.exchange_with_client(&mut first);
        server.exchange_with_client(&mut second);
        first.update();
        second.update();
        (read(&mut first), read(&mut second))
    };
    let data = OwnerHunger {
        current: 4,
        max: 10,
    };
    assert_eq!(sync(&mut server), (vec![data], vec![]));
    let extra = server.world_mut().spawn(NetworkPlayer { client: a }).id();
    assert_eq!(sync(&mut server), (vec![], vec![]));
    server.world_mut().despawn(extra);
    server
        .world_mut()
        .entity_mut(entity)
        .insert(NetworkPlayer { client: b });
    assert_eq!(sync(&mut server), (vec![], vec![data]));
    server.disconnect_client(&mut second);
    assert!(read(&mut second).is_empty());
}

#[test]
fn verified_room_filters_health_keeps_hunger_private_and_stops_on_fault() {
    let mut server = room_candidate(60.);
    let room = RuleRoom::host(&mut server).unwrap();
    let mut client = room_candidate(60.);
    room.join(&mut client).unwrap();
    for app in [&mut server, &mut client] {
        app.finish();
        app.cleanup();
    }
    server.connect_client(&mut client);
    let connection = **client.world().resource::<TestClientEntity>();
    assert!(server.world().get::<AuthorizedClient>(connection).is_some());
    let before = client.world().resource::<RuleTick>().0;
    client.world_mut().run_schedule(FixedUpdate);
    assert_eq!(client.world().resource::<RuleTick>().0, before);
    let id = StableEntityId(902);
    let entity = server
        .world_mut()
        .spawn((
            Replicated,
            id,
            NetworkPlayer { client: connection },
            Transform::default(),
            CoreRequiredPerception::new(4),
            ExactHealth::full(12),
            Hunger::new(4, 8).unwrap(),
        ))
        .id();
    let mut sync = |mask| {
        server
            .world_mut()
            .entity_mut(connection)
            .insert(PerceptionMask(mask));
        server.update();
        server.exchange_with_client(&mut client);
        client.update();
        let world = client.world_mut();
        let replica = world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(e, value)| (*value == id).then_some(e))
            .unwrap();
        assert!(world.get::<Hunger>(replica).is_none());
        world.get::<ExactHealth>(replica).copied()
    };
    assert_eq!(sync(1), None);
    assert_eq!(sync(4), Some(ExactHealth::full(12)));
    assert_eq!(sync(1), None);

    server.insert_resource(RuleFault(Some("failed step".into())));
    server
        .world_mut()
        .entity_mut(entity)
        .insert(CoreRequiredPerception::PUBLIC);
    server.update();
    server.exchange_with_client(&mut client);
    client.update();
    let world = client.world_mut();
    assert_eq!(world.query::<&ExactHealth>().iter(world).count(), 0);
}

#[test]
#[should_panic(expected = "network simulation role changed")]
fn disconnected_client_cannot_be_promoted_in_place() {
    let mut app = endpoint(CoreNetClientPlugin, None);
    app.update();
    app.insert_resource(SimulationRole::OfflineAuthority)
        .update();
}

#[test]
fn listen_server_settles_once_and_replica_waits_for_server_removal() {
    let rules = PreparedRules::builtin(false).unwrap();
    let mut server = endpoint(
        |app: &mut App| {
            app.add_plugins((CoreNetServerPlugin, NetPredictionPlugin));
        },
        Some(rules.clone()),
    );
    let mut client = endpoint(CoreNetClientPlugin, Some(rules));
    server.connect_client(&mut client);
    let connection = **client.world().resource::<TestClientEntity>();
    assert!(server.world().get::<AuthorizedClient>(connection).is_some());
    server
        .world_mut()
        .entity_mut(connection)
        .insert(PerceptionMask(1));
    assert_eq!(
        *server.world().resource::<SimulationRole>(),
        SimulationRole::ServerAuthority
    );
    assert_eq!(
        *client.world().resource::<SimulationRole>(),
        SimulationRole::ClientReplica
    );
    let id = StableEntityId(901);
    client.insert_resource(LocalNetworkPlayer {
        id,
        source: InputSourceId(1),
    });
    let entity = server
        .world_mut()
        .spawn((
            id,
            LocalPlayer,
            Replicated,
            Transform::default(),
            NetworkPlayer { client: connection },
            ExactHealth::full(12),
            Hunger::new(4, 8).unwrap(),
        ))
        .id();
    let tick = server.world().resource::<RuleTick>().0;
    server
        .world_mut()
        .write_message(DamageEvent { entity, amount: 3 });
    server.world_mut().run_schedule(FixedUpdate);
    assert_eq!(server.world().resource::<RuleTick>().0, tick + 1);
    assert_eq!(
        server.world().get::<ExactHealth>(entity).unwrap().current,
        9
    );

    let sync = |server: &mut App, client: &mut App| {
        server.update();
        server.exchange_with_client(client);
        client.update();
    };
    sync(&mut server, &mut client);
    let world = client.world_mut();
    let replica = world
        .query::<(Entity, &StableEntityId)>()
        .iter(world)
        .find_map(|(e, value)| (*value == id).then_some(e))
        .unwrap();
    assert!(world.get::<ExactHealth>(replica).is_none());
    assert!(world.get::<LocalPlayer>(replica).is_some());
    server.world_mut().entity_mut(entity).insert((
        CoreRequiredPerception::PUBLIC,
        Transform::from_xyz(8., 0., 0.),
    ));
    // Duplicate input and an owner pose correction must not replay combat.
    for _ in 0..2 {
        server.world_mut().write_message(FromClient {
            client_id: ClientId::Client(connection),
            message: ClientInput {
                tick: client.world().resource::<SimulationTick>().0,
                input: PlayerInput::NONE,
            },
        });
    }
    sync(&mut server, &mut client);
    assert_eq!(
        server.world().get::<ExactHealth>(entity).unwrap().current,
        9
    );
    let world = client.world_mut();
    assert_eq!(world.get::<Transform>(replica).unwrap().translation.x, 8.);
    assert_eq!(world.get::<ExactHealth>(replica).unwrap().current, 9);
    assert!(world.get::<Hunger>(replica).is_none());
    world.write_message(DamageEvent {
        entity: replica,
        amount: 3,
    });
    world.run_schedule(FixedUpdate);
    assert_eq!(world.get::<ExactHealth>(replica).unwrap().current, 9);
    world.get_mut::<ExactHealth>(replica).unwrap().current = 0;
    world.run_schedule(FixedUpdate);
    assert_eq!(world.get::<ExactHealth>(replica).unwrap().current, 0);
    assert_eq!(world.resource::<Deaths>().count, 0);
    assert_eq!(world.resource::<RuleTick>().0, 0);
    server
        .world_mut()
        .entity_mut(entity)
        .remove::<CoreRequiredPerception>();
    sync(&mut server, &mut client);
    assert!(client.world().get::<ExactHealth>(replica).is_none());
    assert_eq!(client.world().get::<StableEntityId>(replica), Some(&id));
    server.disconnect_client(&mut client);
    assert!(client.world().get_entity(replica).is_err());
}

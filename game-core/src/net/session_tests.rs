use super::*;
use crate::{
    app::CoreGame,
    gameplay::death::{DamageEvent, Deaths},
    rules::{Hunger, PreparedRules, RuleTick},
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
#[should_panic(expected = "network survival requires save support")]
fn refuses_network_survival() {
    let _ = endpoint(
        CoreNetServerPlugin,
        Some(PreparedRules::builtin(true).unwrap()),
    );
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

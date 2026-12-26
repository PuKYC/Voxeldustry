#![cfg(feature = "net")]

use bevy::{prelude::*, state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::{prelude::*, test_app::ServerTestAppExt};
use game_core::{
    app::CoreGame,
    net::{AuthoritativeSnapshot, CoreNetClientPlugin, CoreNetServerPlugin},
};
use game_engine::{backend::GameModule, identity::StableEntityId};
use std::time::Duration;

#[cfg(feature = "physics")]
#[path = "net_loopback/streamed.rs"]
mod streamed;

fn loopback_app(plugin: impl Plugin) -> App {
    loopback_app_with(plugin, |_| {})
}

fn loopback_app_with(plugin: impl Plugin, configure: impl FnOnce(&mut App)) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        20,
    )));
    configure(&mut app);
    CoreGame.build(&mut app);
    app.add_plugins(plugin).finish();
    app.cleanup();
    app
}

fn connected_pair() -> (App, App) {
    let mut server = loopback_app(CoreNetServerPlugin);
    let mut client = loopback_app(CoreNetClientPlugin);
    server.connect_client(&mut client);
    (server, client)
}

#[test]
fn authoritative_motion_crosses_replication_boundary() {
    let (mut server, mut client) = connected_pair();
    let id = StableEntityId(42);
    let connection = **client
        .world()
        .resource::<bevy_replicon::test_app::TestClientEntity>();
    let entity = server
        .world_mut()
        .spawn((
            Replicated,
            id,
            Transform::from_xyz(3., 0., 0.),
            game_core::net::NetworkPlayer { client: connection },
        ))
        .id();
    for x in [3., 7.] {
        server
            .world_mut()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation
            .x = x;
        for _ in 0..4 {
            server.update();
            server.exchange_with_client(&mut client);
            client.update();
        }
        let world = client.world_mut();
        let (sid, state, rendered) = world
            .query::<(
                &StableEntityId,
                &AuthoritativeSnapshot,
                &game_engine::presentation::PresentedTransform,
            )>()
            .single(world)
            .unwrap();
        assert_eq!(*sid, id);
        assert_eq!(state.state.translation.x, x);
        assert_eq!(rendered.curr.position[0], x);
    }
    server.disconnect_client(&mut client);
    assert_eq!(
        client
            .world_mut()
            .query::<&AuthoritativeSnapshot>()
            .iter(client.world())
            .count(),
        0
    );
}

fn owner_pair() -> (App, App, Entity, Entity, game_engine::input::InputSourceId) {
    spawn_owner(connected_pair())
}

fn spawn_owner(
    (mut server, mut client): (App, App),
) -> (App, App, Entity, Entity, game_engine::input::InputSourceId) {
    use bevy_replicon::test_app::TestClientEntity;
    use game_core::{
        input::control::{ControlledBy, InputSourceId, LocalPlayer},
        net::{Facing, LocalNetworkPlayer, NetworkPlayer, Velocity},
    };
    use game_engine::actor::ActorRuntime;
    let connection = **client.world().resource::<TestClientEntity>();
    let id = StableEntityId(9);
    let source = InputSourceId(1);
    client.insert_resource(LocalNetworkPlayer { id, source });
    let player = server
        .world_mut()
        .spawn((
            Replicated,
            id,
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing { yaw: 0., pitch: 0. },
            game_core::actor::MoveDirection::default(),
            game_core::actor::LookDelta::default(),
            game_engine::input::PlayerInput::default(),
            game_core::input::ActorInputCaps::default(),
            ControlledBy { source },
            NetworkPlayer { client: connection },
        ))
        .id();
    let archetype = server
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    game_core::actor::attach_actor(server.world_mut(), player, archetype).unwrap();
    for app in [&mut server, &mut client] {
        let dt = app.world().resource::<Time<Fixed>>().timestep();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(dt));
    }
    for _ in 0..5 {
        server.update();
        server.exchange_with_client(&mut client);
        client.update();
    }
    let owner = client
        .world_mut()
        .query_filtered::<Entity, With<LocalPlayer>>()
        .single(client.world())
        .unwrap();
    (server, client, player, owner, source)
}

#[test]
fn delayed_inputs_and_pose_correction_do_not_repeat_starvation() {
    use game_core::{
        app::CoreGameBuilder,
        input::{raw::RawInputFrame, staging::InputStaging, CoreActions},
        net::RuleRoom,
        privacy::ExactHealth,
        rules::{Hunger, RuleTick},
    };
    let candidate = || {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            StatesPlugin,
            RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
        ));
        let dt = app.world().resource::<Time<Fixed>>().timestep();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(dt));
        CoreGameBuilder::default()
            .offline_rules(true)
            .prepare()
            .unwrap()
            .install(&mut app);
        app
    };
    let (mut server, mut client) = (candidate(), candidate());
    let room = RuleRoom::host(&mut server).unwrap();
    room.join(&mut client).unwrap();
    for app in [&mut server, &mut client] {
        app.finish();
        app.cleanup();
    }
    server.connect_client(&mut client);
    let (mut server, mut client, player, owner, source) = spawn_owner((server, client));
    server
        .world_mut()
        .entity_mut(player)
        .insert((ExactHealth::full(3), Hunger::new(0, 10).unwrap()));
    let before = server.world().resource::<RuleTick>().0;
    for step in 1..=64 {
        if step == 60 {
            for _ in 0..4 {
                let (frame, _) = RawInputFrame::from_names::<CoreActions>(
                    ["move_right"],
                    [],
                    [],
                    (1., 0.),
                    (0., 0.),
                    1,
                    0,
                );
                client
                    .world()
                    .resource::<InputStaging>()
                    .submit(source, frame);
                client.update();
            }
            server.exchange_with_client(&mut client);
        }
        server.update();
        server.exchange_with_client(&mut client);
        client
            .world_mut()
            .get_mut::<Transform>(owner)
            .unwrap()
            .translation
            .y = 99.;
        client.update();
        assert_eq!(server.world().resource::<RuleTick>().0, before + step);
        assert_eq!(client.world().resource::<RuleTick>().0, 0);
        assert!(client.world().get::<Hunger>(owner).is_none());
        assert_eq!(
            server.world().get::<ExactHealth>(player).unwrap().current,
            if step < 61 { 3 } else { 2 }
        );
    }
    assert_ne!(motion(&client, owner).translation.y, 99.);
}

fn motion(app: &App, player: Entity) -> game_core::net::Snapshot {
    let e = app.world().entity(player);
    game_core::net::Snapshot {
        translation: e.get::<Transform>().unwrap().translation,
        velocity: e.get::<game_core::net::Velocity>().unwrap().linear,
        yaw: e.get::<game_core::net::Facing>().unwrap().yaw,
    }
}

#[test]
fn idle_input_ack_advances_only_on_the_owner_replica() {
    use game_core::net::OwnerInputAck;
    let (mut server, mut owner, player, local, _) = owner_pair();
    let mut observer = loopback_app(CoreNetClientPlugin);
    server.connect_client(&mut observer);
    let connection = **observer
        .world()
        .resource::<bevy_replicon::test_app::TestClientEntity>();
    server.world_mut().spawn((
        game_core::net::NetworkPlayer { client: connection },
        Transform::default(),
        game_engine::aoi::AoiObserver::new(10.),
    ));
    server
        .world_mut()
        .entity_mut(player)
        .insert(game_engine::spatial::Size(None));
    let baseline = *server.world().get::<AuthoritativeSnapshot>(player).unwrap();
    let mut first_ack = None;
    for _ in 0..6 {
        server.update();
        for client in [&mut owner, &mut observer] {
            server.exchange_with_client(client);
            client.update();
        }
        let world = observer.world_mut();
        let (id, pose, private_ack) = world
            .query::<(
                &StableEntityId,
                &AuthoritativeSnapshot,
                Option<&OwnerInputAck>,
            )>()
            .single(world)
            .expect("observer must receive the public avatar");
        assert_eq!(*id, StableEntityId(9));
        assert_eq!(*pose, baseline);
        assert!(private_ack.is_none());
        assert_eq!(
            owner.world().get::<AuthoritativeSnapshot>(local),
            Some(&baseline)
        );
        let ack = owner.world().get::<OwnerInputAck>(local).unwrap();
        assert_eq!(ack.pose_tick, baseline.tick);
        assert_eq!(Some(ack), server.world().get::<OwnerInputAck>(player));
        if let Some(previous) = first_ack.replace(ack.input_tick) {
            assert!(
                ack.input_tick > previous,
                "idle inputs must advance the owner ack"
            );
        }
    }
}

#[test]
fn delayed_input_burst_converges_at_each_acknowledged_boundary() {
    use game_core::input::{raw::RawInputFrame, staging::InputStaging, CoreActions};
    use game_engine::actor::ActorRuntime;
    use game_engine::input::SimulationTick;
    let (mut server, mut client, player, owner, source) = owner_pair();
    let mut predicted = Vec::new();
    // Advance only the client: all these messages will cross in one burst.
    for (action, axis, turn) in [
        ("move_right", (1., 0.), 3.),
        ("move_forward", (0., 1.), -5.),
        ("move_left", (-1., 0.), 7.),
        ("move_back", (0., -1.), 1.),
    ] {
        let (frame, _) =
            RawInputFrame::from_names::<CoreActions>([action], [], [], axis, (turn, 0.), 1, 0);
        client
            .world()
            .resource::<InputStaging>()
            .submit(source, frame);
        client.update();
        predicted.push((
            client.world().resource::<SimulationTick>().0,
            motion(&client, owner),
        ));
    }
    let (_, latest) = *predicted.last().unwrap();
    assert_ne!(latest.translation, Vec3::ZERO);
    assert_ne!(latest.yaw, 0.);
    assert_eq!(motion(&server, player).translation, Vec3::ZERO);
    // Keep receiving/reconciling, but do not create additional local inputs.
    client.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    server.exchange_with_client(&mut client);
    let mut observed = 0;
    for _ in 0..12 {
        server.update();
        server.exchange_with_client(&mut client);
        // A stale uncorrected transform must not accidentally pass this comparison.
        client
            .world_mut()
            .get_mut::<Transform>(owner)
            .unwrap()
            .translation
            .y = 99.;
        client.update();
        let snapshot = client.world().get::<AuthoritativeSnapshot>(owner).unwrap();
        let (tick, expected) = predicted[observed];
        if snapshot.input_tick != Some(tick) {
            continue;
        }
        assert_eq!(
            snapshot.state, expected,
            "authority vs prediction at input {tick}"
        );
        assert_eq!(motion(&server, player), expected);
        assert_eq!(
            motion(&client, owner),
            latest,
            "replay remaining inputs after {tick}"
        );
        observed += 1;
        if observed == predicted.len() {
            break;
        }
    }
    assert_eq!(
        observed,
        predicted.len(),
        "every input in the burst must be acknowledged"
    );
}

#[test]
fn listen_server_local_network_player_advances_once() {
    use game_core::{
        actor::MoveDirection,
        net::{Facing, NetworkPlayer, Velocity},
        net::{NetPredictionPlugin, ACCEL, MAX_SPEED},
    };
    use game_engine::actor::{ActorEvent, ActorMessage, ActorOrder, ActorRuntime};
    use game_engine::input::{LocalPlayer, PlayerInput};
    let mut app = loopback_app(|app: &mut App| {
        app.add_plugins((CoreNetServerPlugin, NetPredictionPlugin));
    });
    app.update();
    let client = app.world_mut().spawn_empty().id();
    let input = PlayerInput {
        move_x: game_engine::math::FixedPoint::from_num(1),
        ..PlayerInput::NONE
    };
    let entity = app
        .world_mut()
        .spawn((
            LocalPlayer,
            NetworkPlayer { client },
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing { yaw: 0., pitch: 0. },
            MoveDirection {
                axis: Vec2::new(1.0, 0.0),
            },
        ))
        .id();
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    game_core::actor::attach_actor(app.world_mut(), entity, archetype).unwrap();
    app.world_mut()
        .resource_mut::<bevy::ecs::message::Messages<ActorMessage>>()
        .write(ActorMessage {
            target: entity,
            order: ActorOrder {
                producer: 0xFFFF_FFFC,
                sequence: 1,
            },
            event: ActorEvent::Move,
        });
    let dt = app
        .world()
        .resource::<Time<Fixed>>()
        .timestep()
        .as_secs_f32();
    let expected = motion(&app, entity).advance(&input, MAX_SPEED, ACCEL, dt);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(motion(&app, entity), expected);
}

#[test]
fn aoi_and_component_privacy_compose_per_client() {
    use bevy_replicon::test_app::TestClientEntity;
    use game_core::{
        net::NetworkPlayer,
        privacy::{
            CoreRequiredPerception, ExactHealth, InventoryContents, PerceptionMask, StealthDetail,
        },
    };
    use game_engine::{aoi::AoiObserver, spatial::Size};

    let (mut server, mut scout) = connected_pair();
    let mut guest = loopback_app(CoreNetClientPlugin);
    let target_id = StableEntityId(301);
    let target = server
        .world_mut()
        .spawn((
            Replicated,
            target_id,
            Transform::default(),
            Size(None),
            CoreRequiredPerception::new(1),
            ExactHealth::full(17),
            InventoryContents(vec![5]),
            StealthDetail {
                is_hidden: true,
                source_ability: 3,
            },
        ))
        .id();
    // The target predates the second connection. Neither unbound client should see it.
    server.connect_client(&mut guest);
    let tick = |server: &mut App, scout: &mut App, guest: &mut App| {
        server.update();
        for client in [scout, guest] {
            server.exchange_with_client(client);
            client.update();
        }
    };
    let replica = |app: &mut App| {
        let world = app.world_mut();
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(e, id)| (*id == target_id).then_some(e))
    };
    tick(&mut server, &mut scout, &mut guest);
    assert!(replica(&mut scout).is_none());
    assert!(replica(&mut guest).is_none());

    let scout_connection = **scout.world().resource::<TestClientEntity>();
    let guest_connection = **guest.world().resource::<TestClientEntity>();
    server
        .world_mut()
        .entity_mut(scout_connection)
        .insert(PerceptionMask(1));
    let scout_avatar = server
        .world_mut()
        .spawn((
            NetworkPlayer {
                client: scout_connection,
            },
            Transform::default(),
            AoiObserver::new(10.),
        ))
        .id();
    server.world_mut().spawn((
        NetworkPlayer {
            client: guest_connection,
        },
        Transform::default(),
        AoiObserver::new(10.),
    ));
    // The public ID must arrive even when every private component is withheld.
    let check = |app: &mut App, health: Option<i32>| {
        let e = replica(app).expect("target inside AOI must remain visible");
        let entity = app.world().entity(e);
        assert_eq!(entity.get::<ExactHealth>().map(|h| h.current), health);
        assert_eq!(
            entity.get::<InventoryContents>().map(|i| i.0.as_slice()),
            health.map(|_| &[5][..])
        );
        assert_eq!(
            entity
                .get::<StealthDetail>()
                .map(|s| (s.is_hidden, s.source_ability)),
            health.map(|_| (true, 3))
        );
    };
    tick(&mut server, &mut scout, &mut guest);
    check(&mut scout, Some(17));
    check(&mut guest, None);

    // Leaving AOI despawns the whole entity, even for an authorized observer.
    server
        .world_mut()
        .entity_mut(scout_avatar)
        .insert(Transform::from_xyz(100., 0., 0.));
    server
        .world_mut()
        .entity_mut(guest_connection)
        .insert(PerceptionMask(1));
    server
        .world_mut()
        .get_mut::<ExactHealth>(target)
        .unwrap()
        .current = 12;
    tick(&mut server, &mut scout, &mut guest);
    assert!(replica(&mut scout).is_none());
    check(&mut guest, Some(12));

    // Re-entry sends current values; revocation removes only private components.
    server
        .world_mut()
        .entity_mut(scout_avatar)
        .insert(Transform::default());
    server
        .world_mut()
        .entity_mut(guest_connection)
        .insert(PerceptionMask(2));
    tick(&mut server, &mut scout, &mut guest);
    check(&mut scout, Some(12));
    check(&mut guest, None);
}

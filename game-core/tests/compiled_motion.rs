//! API4 新版运动插件的真实双端回环验收。

#![cfg(feature = "net")]

use std::{
    fs,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bevy::{prelude::*, state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::{
    prelude::*,
    test_app::{ServerTestAppExt, TestClientEntity},
};
use game_core::{
    actor::{CoreActorPlugin, LookDelta, MoveDirection},
    input::{
        raw::RawInputFrame, staging::InputStaging, ActorInputCaps, CoreActions, ReadOnlySession,
    },
    net::{
        AuthoritativeSnapshot, ClientInput, CompiledMotionReplicaPlugin,
        CompiledMotionServerPlugin, CompiledNetReplicaPlugin, CompiledNetServerPlugin,
        CompiledServerScope, CoreNetSharedPlugin, Facing, LocalNetworkPlayer, NetworkPlayer,
        OwnerHunger, OwnerInputAck, PlayerInput, ServerInputStats, Velocity,
    },
    privacy::{ExactHealth, InventoryContents, StealthDetail},
    rules::{Hunger, PreparedRules, SimulationRole},
    simulation_rules::compile_survival_simulation,
    spec::ClientBridge,
};
use game_engine::{
    aoi::{AoIPlugin, AoiObserver},
    definition::CompiledSimulation,
    identity::{StableEntityId, StableIdPlugin},
    input::{InputPlugin, InputSourceId, LocalPlayer, SimulationTick},
    math::FixedPoint,
    net::{ProjectionAuthority, ProjectionNetConfig},
    presentation::field_samples::FieldSampleConfig,
    simulation::{self, Budget, SimulationState},
    spatial::{Size, SpatialPlugin},
};

fn fixed_step() -> Duration {
    Duration::from_secs_f64(1.0 / 60.0)
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-compiled-motion-{tag}-{}-{nanos}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&path).expect("创建临时目录");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn base_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step()));
    app
}

fn server_fixture(aoi: bool) -> (App, CompiledSimulation) {
    let compiled = compile_survival_simulation().expect("可信生存模拟可编译");
    let mut app = base_app();
    if aoi {
        app.add_plugins((
            SpatialPlugin::<GlobalTransform, Size>::new(32.0),
            AoIPlugin::<GlobalTransform>::default(),
        ));
    }
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装 API4 运行时");
    app.add_plugins((
        InputPlugin::<CoreActions>::default(),
        StableIdPlugin,
        CoreActorPlugin,
    ));
    let base = CompiledNetServerPlugin::new(compiled.clone(), dynamic);
    let base = if aoi { base.with_aoi_filter() } else { base };
    app.add_plugins((base, CompiledMotionServerPlugin));
    app.finish();
    app.cleanup();
    (app, compiled)
}

fn client_fixture(compiled: &CompiledSimulation) -> App {
    let bridge = ClientBridge::new(1);
    let mut app = base_app();
    app.add_plugins((InputPlugin::<CoreActions>::default(), StableIdPlugin));
    app.add_plugins(CompiledNetReplicaPlugin::with_config(
        compiled.clone(),
        bridge.field_frame_slot(),
        ProjectionNetConfig::default(),
        FieldSampleConfig::default(),
        0,
    ));
    app.add_plugins(CompiledMotionReplicaPlugin);
    app.finish();
    app.cleanup();
    app
}

fn pump(server: &mut App, clients: &mut [&mut App]) {
    server.update();
    for client in clients {
        server.exchange_with_client(&mut **client);
        client.update();
    }
}

fn connect(server: &mut App, client: &mut App) -> Entity {
    server.connect_client(client);
    let connection = **client.world().resource::<TestClientEntity>();
    for _ in 0..32 {
        if server.world().get::<AuthorizedClient>(connection).is_some()
            && server
                .world()
                .resource::<ProjectionAuthority>()
                .observer_for(connection)
                .is_some()
        {
            return connection;
        }
        pump(server, &mut [client]);
    }
    panic!("连接未在协议校验后授权");
}

fn find_replica(app: &mut App, id: StableEntityId) -> Option<Entity> {
    let world = app.world_mut();
    world
        .query::<(Entity, &StableEntityId)>()
        .iter(world)
        .find_map(|(entity, value)| (*value == id).then_some(entity))
}

fn spawn_avatar(
    server: &mut App,
    id: StableEntityId,
    client: Entity,
    source: InputSourceId,
) -> Entity {
    let entity = server
        .world_mut()
        .spawn((
            Replicated,
            id,
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing::default(),
            NetworkPlayer { client },
            PlayerInput::NONE,
            game_engine::input::ControlledBy { source },
            MoveDirection::default(),
            LookDelta::default(),
            ActorInputCaps::default(),
            Size(None),
        ))
        .id();
    server.world_mut().entity_mut(entity).insert((
        ExactHealth::full(12),
        Hunger::new(4, 8).unwrap(),
        InventoryContents(vec![7]),
        StealthDetail {
            is_hidden: true,
            source_ability: 2,
        },
        OwnerHunger { current: 4, max: 8 },
    ));
    let archetype = server
        .world()
        .resource::<game_engine::actor::ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    game_core::actor::attach_actor(server.world_mut(), entity, archetype).unwrap();
    entity
}

fn acked(app: &App, entity: Entity) -> Option<u32> {
    let entity = app.world().entity(entity);
    let snapshot = entity
        .get::<AuthoritativeSnapshot>()
        .and_then(|snapshot| snapshot.input_tick);
    let ack = entity.get::<OwnerInputAck>().map(|ack| ack.input_tick);
    snapshot.into_iter().chain(ack).max()
}

fn submit(client: &mut App, source: InputSourceId, action: &str, axis: (f32, f32)) {
    let (frame, unknown) =
        RawInputFrame::from_names::<CoreActions>([action], [], [], axis, (0.0, 0.0), 1, 0);
    assert!(unknown.is_empty());
    client
        .world()
        .resource::<InputStaging>()
        .submit(source, frame);
}

#[test]
fn two_peer_loopback_validates_input_and_gates_pause_and_fault() {
    let (mut server, compiled) = server_fixture(false);
    let mut client = client_fixture(&compiled);
    let connection = connect(&mut server, &mut client);
    let id = StableEntityId(77);
    let source = InputSourceId(9);
    let avatar = spawn_avatar(&mut server, id, connection, source);
    server
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(id, connection);
    client.insert_resource(LocalNetworkPlayer { id, source });
    for _ in 0..8 {
        pump(&mut server, &mut [&mut client]);
    }
    let replica = find_replica(&mut client, id).expect("授权客户端应收到运动实体");
    for _ in 0..8 {
        if client.world().get::<LocalPlayer>(replica).is_some() {
            break;
        }
        pump(&mut server, &mut [&mut client]);
    }
    let world = client.world();
    assert!(world.get::<LocalPlayer>(replica).is_some());
    assert!(world.get::<AuthoritativeSnapshot>(replica).is_some());
    assert!(world.get::<ExactHealth>(replica).is_none());
    assert!(world.get::<Hunger>(replica).is_none());
    assert!(world.get::<InventoryContents>(replica).is_none());
    assert!(world.get::<StealthDetail>(replica).is_none());
    assert!(world.get::<OwnerHunger>(replica).is_none());

    let before = acked(&server, avatar).unwrap_or(0);
    for _ in 0..8 {
        submit(&mut client, source, "move_right", (1.0, 0.0));
        pump(&mut server, &mut [&mut client]);
    }
    for _ in 0..4 {
        pump(&mut server, &mut [&mut client]);
    }
    let after = acked(&server, avatar).expect("服务端应确认有效输入");
    assert!(after > before, "有效输入应推进 ack: {before} -> {after}");
    assert!(acked(&client, replica).is_some(), "副本应收到权威 ack");

    let mut observer = client_fixture(&compiled);
    let _observer_connection = connect(&mut server, &mut observer);
    let rejected_before = server
        .world()
        .resource::<ServerInputStats>()
        .rejected_unauthorized;
    observer.world_mut().write_message(ClientInput {
        tick: server.world().resource::<SimulationTick>().0 + 3,
        input: PlayerInput {
            move_x: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        },
    });
    for _ in 0..4 {
        pump(&mut server, &mut [&mut observer]);
    }
    assert!(
        server
            .world()
            .resource::<ServerInputStats>()
            .rejected_unauthorized
            > rejected_before,
        "未绑定所有者的连接输入必须被拒绝"
    );

    let rejected_actions = server
        .world()
        .resource::<ServerInputStats>()
        .rejected_actions;
    let tick = client.world().resource::<SimulationTick>().0 + 5;
    client.world_mut().write_message(ClientInput {
        tick,
        input: PlayerInput {
            held: 1u64 << 63,
            ..PlayerInput::NONE
        },
    });
    for _ in 0..4 {
        pump(&mut server, &mut [&mut client]);
    }
    assert!(
        server
            .world()
            .resource::<ServerInputStats>()
            .rejected_actions
            > rejected_actions,
        "非法动作位必须被拒绝"
    );

    assert!(simulation::pause(server.world_mut()));
    let paused_snapshot = *server.world().get::<AuthoritativeSnapshot>(avatar).unwrap();
    let paused_ack = acked(&server, avatar);
    for _ in 0..6 {
        submit(&mut client, source, "move_left", (-1.0, 0.0));
        pump(&mut server, &mut [&mut client]);
    }
    assert_eq!(
        server
            .world()
            .get::<AuthoritativeSnapshot>(avatar)
            .unwrap()
            .state,
        paused_snapshot.state,
        "暂停时不得采样或推进运动"
    );
    assert_eq!(acked(&server, avatar), paused_ack, "暂停时不得确认输入");
    assert!(simulation::resume(server.world_mut()));
    for _ in 0..8 {
        submit(&mut client, source, "move_forward", (0.0, 1.0));
        pump(&mut server, &mut [&mut client]);
    }
    assert!(
        acked(&server, avatar).unwrap_or(0) > paused_ack.unwrap_or(0),
        "恢复后应继续接受输入"
    );

    let faulted_snapshot = *server.world().get::<AuthoritativeSnapshot>(avatar).unwrap();
    server
        .world_mut()
        .resource_mut::<SimulationState>()
        .fail_host("loopback fault");
    for _ in 0..4 {
        pump(&mut server, &mut [&mut client]);
    }
    assert_eq!(
        server.world().get::<AuthoritativeSnapshot>(avatar).unwrap(),
        &faulted_snapshot,
        "故障时不得继续发布运动快照"
    );
    assert!(
        find_replica(&mut client, id).is_none(),
        "故障后运动实体必须从副本撤下"
    );
}

#[test]
fn aoi_and_scope_gate_motion_without_fixed_step() {
    let (mut server, compiled) = server_fixture(true);
    let mut alice = client_fixture(&compiled);
    let mut bob = client_fixture(&compiled);
    let alice_connection = connect(&mut server, &mut alice);
    let bob_connection = connect(&mut server, &mut bob);
    let id = StableEntityId(88);
    server.world_mut().spawn((
        Replicated,
        id,
        Transform::default(),
        GlobalTransform::default(),
        Size(None),
        AoiObserver::new(20.0),
        NetworkPlayer {
            client: alice_connection,
        },
    ));
    let bob_observer = server
        .world_mut()
        .spawn((
            Transform::from_xyz(1000.0, 0.0, 0.0),
            GlobalTransform::from_xyz(1000.0, 0.0, 0.0),
            Size(None),
            AoiObserver::new(20.0),
            NetworkPlayer {
                client: bob_connection,
            },
        ))
        .id();
    {
        let mut scope = server.world_mut().resource_mut::<CompiledServerScope>();
        scope.allow(id, alice_connection);
        scope.allow(id, bob_connection);
    }
    for _ in 0..16 {
        pump(&mut server, &mut [&mut alice, &mut bob]);
    }
    assert!(
        find_replica(&mut alice, id).is_some(),
        "Alice 在 scope 与自身 AOI 内"
    );
    assert!(
        find_replica(&mut bob, id).is_none(),
        "Bob 在 AOI 外不得越权看到运动实体"
    );

    server
        .world_mut()
        .entity_mut(bob_observer)
        .insert((Transform::default(), GlobalTransform::default()));
    for _ in 0..16 {
        pump(&mut server, &mut [&mut alice, &mut bob]);
        if find_replica(&mut bob, id).is_some() {
            break;
        }
    }
    assert!(
        find_replica(&mut bob, id).is_some(),
        "进入 AOI 后应收到授权运动实体"
    );

    for app in [&mut server, &mut alice, &mut bob] {
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    }
    let tick = simulation::state(server.world()).expect("模拟状态").tick();
    server.world_mut().entity_mut(bob_observer).insert((
        Transform::from_xyz(1000.0, 0.0, 0.0),
        GlobalTransform::from_xyz(1000.0, 0.0, 0.0),
    ));
    for _ in 0..4 {
        pump(&mut server, &mut [&mut alice, &mut bob]);
    }
    assert_eq!(
        simulation::state(server.world()).expect("模拟状态").tick(),
        tick
    );
    assert!(
        find_replica(&mut bob, id).is_none(),
        "移出 AOI 后无固定步也必须撤下运动实体"
    );

    assert!(server
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .clear(id));
    for _ in 0..4 {
        pump(&mut server, &mut [&mut alice, &mut bob]);
    }
    assert!(
        find_replica(&mut alice, id).is_none(),
        "取消 scope 后无固定步也必须撤下运动实体"
    );
}

#[test]
fn motion_plugin_rejects_legacy_reversed_roles_and_duplicates() {
    let compiled = compile_survival_simulation().expect("可信生存模拟可编译");

    let mut app = base_app();
    app.add_plugins(CoreNetSharedPlugin);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledMotionServerPlugin);
    }));
    assert!(result.is_err(), "旧 CoreNetSharedPlugin 必须被拒绝");

    let mut app = base_app();
    app.insert_resource(PreparedRules::builtin(true).unwrap());
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledMotionServerPlugin);
    }));
    assert!(result.is_err(), "旧 PreparedRules 资源必须被拒绝");

    let mut app = base_app();
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装 API4 运行时");
    app.add_plugins(CompiledNetServerPlugin::new(compiled.clone(), dynamic));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledMotionReplicaPlugin);
    }));
    assert!(result.is_err(), "服务器角色不得安装运动副本插件");

    let mut app = base_app();
    app.add_plugins(CompiledNetReplicaPlugin::new(
        compiled.clone(),
        ClientBridge::new(1).field_frame_slot(),
    ));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledMotionServerPlugin);
    }));
    assert!(result.is_err(), "副本角色不得安装运动服务器插件");

    let mut app = base_app();
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装 API4 运行时");
    app.add_plugins(CompiledNetServerPlugin::new(compiled, dynamic));
    app.add_plugins(CompiledMotionServerPlugin);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledMotionServerPlugin);
    }));
    assert!(result.is_err(), "同一运动插件不得重复安装");
}

#[test]
fn streamed_player_admission_uses_incoming_and_installed_player_systems() {
    use game_core::{
        net::queue_streamed_player,
        simulation_rules::CompiledSurvivalHost,
        world::streaming::compiled::{create_with_plugins, CompiledStreamingConfig},
    };
    use game_engine::{body_key::BodyKey, dynamic::DynamicWorld, voxel::VoxVolume};

    let root = TempRoot::new("admission");
    let mut server = create_with_plugins(root.path(), CompiledStreamingConfig::new(1, 1), |app| {
        app.add_plugins(StatesPlugin);
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.add_plugins(RepliconPlugins.set(ServerPlugin::new(PostUpdate)));
        let simulation = app
            .world()
            .get_resource::<CompiledSurvivalHost>()
            .ok_or_else(|| "缺少 CompiledSurvivalHost".to_string())?
            .simulation()
            .clone();
        let dynamic = DynamicWorld::bind_compiled(app.world_mut(), &simulation)
            .map_err(|error| error.to_string())?;
        app.add_plugins(CompiledNetServerPlugin::new(simulation, dynamic));
        app.add_plugins(CompiledMotionServerPlugin);
        Ok(())
    })
    .expect("真实编译流式房间应装配网络与运动插件");
    let terrain_id = {
        let world = server.world_mut();
        let mut query = world.query_filtered::<(Entity, &StableEntityId), With<VoxVolume>>();
        let (_, stable) = query.single(world).expect("唯一地形体");
        *stable
    };
    let compiled = server
        .world()
        .get_resource::<CompiledSurvivalHost>()
        .expect("编译流式宿主")
        .simulation()
        .clone();
    let mut client = client_fixture(&compiled);
    let connection = connect(&mut server, &mut client);
    let body = BodyKey::new(terrain_id);
    let source = InputSourceId(7);
    let first = queue_streamed_player(server.world_mut(), connection, source, body, Vec3::ZERO)
        .expect("新版房间准入应能使用真实 ActorSpawnQueue 登记角色");
    assert!(
        queue_streamed_player(server.world_mut(), connection, source, body, Vec3::ZERO).is_none(),
        "同一连接不得重复登记角色"
    );
    server
        .world_mut()
        .entity_mut(connection)
        .remove::<AuthorizedClient>();
    server
        .world_mut()
        .entity_mut(connection)
        .insert(AuthorizedClient);
    let next = queue_streamed_player(server.world_mut(), connection, source, body, Vec3::ZERO)
        .expect("撤权应取消旧排队并可重新登记");
    assert_ne!(first, next);
    assert!(
        !server.world().contains_resource::<ReadOnlySession>(),
        "准入世界仍为可写权威"
    );
    assert_eq!(
        server.world().get_resource::<SimulationRole>().copied(),
        Some(SimulationRole::ServerAuthority)
    );
}

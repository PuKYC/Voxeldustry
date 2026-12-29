//! 无体素温控投影的双客户端 Replicon 回环验收。
//!
//! 使用真实 `MinimalPlugins + RepliconPlugins` 测试传输，经 `ProjectionServerPlugin`
//! / `ProjectionClientPlugin` 的逐连接有序可靠消息交换目录握手、数据帧、ACK 与
//! 重同步，不依赖 game-core、体素或套接字。

#![cfg(feature = "net")]

use std::time::Duration;

use bevy::{prelude::*, state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::{
    prelude::*,
    test_app::{ServerTestAppExt, TestClientEntity},
};
use game_engine::{
    definition::{
        CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization,
        RuleCapabilities, StableTypeId,
    },
    dynamic::DynamicWorld,
    identity::StableEntityId,
    modding::{preflight_api4, ManifestInput},
    net::{
        DeferProjectionUntilPostUpdate, ProjectionAuthority, ProjectionClient,
        ProjectionClientPlugin, ProjectionDownstream, ProjectionPublish, ProjectionSample,
        ProjectionServerPlugin, ProjectionUpstream, MAX_PROJECTION_SAMPLES_PER_FRAME,
    },
    projection::{ProjectedComponent, ProjectedEntity, ProjectedValue, MAX_WIRE_BYTES},
    simulation::SimulationState,
};

const ENGINE_MANIFEST: &str = include_str!("fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str = include_str!("fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str = include_str!("fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str = include_str!("fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("fixtures/incubator/lab/views/thermal.jsonc");

const THERMAL: StableTypeId = StableTypeId::new(7001);
const FIXED_STEP: Duration = Duration::from_millis(20);

fn compiled_incubator() -> CompiledSimulation {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("温控清单预检必须成功");
    preflight
        .compile_simulation(
            &[
                DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
                DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
                DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
            ],
            &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
            &[DeclarationFile::new(
                "lab",
                "views/thermal.jsonc",
                LAB_VIEWS,
            )],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("温控夹具必须通过唯一装配入口")
}

fn base_app(fixed_step: Duration) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(Time::<Fixed>::from_duration(fixed_step));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step));
    app
}

struct ServerFixture {
    app: App,
    dynamic: DynamicWorld,
    entity: Entity,
    stable: StableEntityId,
}

fn server_app() -> ServerFixture {
    server_app_with_config(game_engine::net::ProjectionNetConfig::default())
}

fn server_app_with_config(config: game_engine::net::ProjectionNetConfig) -> ServerFixture {
    let compiled = compiled_incubator();
    let mut app = base_app(FIXED_STEP);
    let dynamic = DynamicWorld::bind(app.world_mut(), compiled.definition()).expect("绑定动态定义");
    let (entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("生成无空间温控实体");
    app.add_plugins(ProjectionServerPlugin::with_config(
        compiled,
        dynamic.clone(),
        config,
    ));
    app.finish();
    app.cleanup();
    ServerFixture {
        app,
        dynamic,
        entity,
        stable,
    }
}

fn client_app(fixed_step: Duration, config: game_engine::net::ProjectionNetConfig) -> App {
    let mut app = base_app(fixed_step);
    app.add_plugins(ProjectionClientPlugin::with_config(config));
    app.finish();
    app.cleanup();
    app
}

fn default_client_app() -> App {
    client_app(FIXED_STEP, game_engine::net::ProjectionNetConfig::default())
}

fn pump(server: &mut App, clients: &mut [&mut App]) {
    server.update();
    for client in clients {
        server.exchange_with_client(&mut **client);
        client.update();
    }
}

fn connect_authorized(server: &mut App, client: &mut App) -> Entity {
    server.connect_client(client);
    let connection = **client.world().resource::<TestClientEntity>();
    for _ in 0..12 {
        if server.world().get::<AuthorizedClient>(connection).is_some()
            && server
                .world()
                .resource::<ProjectionAuthority>()
                .observer_for(connection)
                .is_some()
        {
            return connection;
        }
        pump(server, &mut [&mut *client]);
    }
    panic!("连接未在协议校验后绑定到投影观察者");
}

fn client_projection(app: &App) -> &ProjectionClient {
    app.world().resource::<ProjectionClient>()
}

fn client_entity(app: &App, id: StableEntityId) -> Option<ProjectedEntity> {
    client_projection(app).state()?.entity(id).cloned()
}

fn client_session(app: &App) -> Option<game_engine::projection::SessionId> {
    client_projection(app)
        .state()
        .and_then(|state| state.session())
}

fn thermal(entity: &ProjectedEntity) -> Option<&ProjectedComponent> {
    entity
        .components
        .iter()
        .find(|component| component.component == "lab:thermal")
}

fn replication<'a>(
    component: &'a ProjectedComponent,
    name: &str,
) -> Option<&'a game_engine::projection::ProjectedReplicationField> {
    component
        .replication
        .iter()
        .find(|field| field.name == name)
}

fn presentation<'a>(
    component: &'a ProjectedComponent,
    alias: &str,
) -> Option<&'a game_engine::projection::ProjectedPresentationField> {
    component
        .presentation
        .iter()
        .find(|field| field.alias == alias)
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "显示值 {actual} 应接近 {expected}"
    );
}

fn write_current(host: &mut ServerFixture, value: i32) {
    host.dynamic
        .write_field(
            host.app.world_mut(),
            host.entity,
            THERMAL,
            FieldId::new(1),
            FieldValue::I32(value),
        )
        .expect("写入当前温度");
}

#[derive(Resource)]
struct DeferredRevokeProbe {
    stable: StableEntityId,
    saw_outbound: bool,
    done: bool,
}

fn probe_outbound_and_revoke_owner(
    mut probe: ResMut<DeferredRevokeProbe>,
    mut authority: ResMut<ProjectionAuthority>,
    outbound: Option<Res<Messages<ToClients<ProjectionDownstream>>>>,
) {
    if probe.done {
        return;
    }
    probe.saw_outbound = outbound
        .as_ref()
        .is_some_and(|messages| messages.iter_current_update_messages().next().is_some());
    let _ = authority.set_owner(probe.stable, None);
    probe.done = true;
}

#[derive(Resource)]
struct DeferredFaultProbe {
    saw_outbound: bool,
    done: bool,
}

fn probe_outbound_and_fail_simulation(
    mut probe: ResMut<DeferredFaultProbe>,
    outbound: Option<Res<Messages<ToClients<ProjectionDownstream>>>>,
    mut simulation: ResMut<SimulationState>,
) {
    if probe.done {
        return;
    }
    probe.saw_outbound = outbound
        .as_ref()
        .is_some_and(|messages| messages.iter_current_update_messages().next().is_some());
    simulation.fail_host("deferred projection fault regression");
    probe.done = true;
}

#[test]
fn two_clients_receive_real_thermal_projection_and_revocation_transfer() {
    let mut host = server_app();
    let stable = host.stable;
    let mut alice = default_client_app();
    let mut bob = default_client_app();

    let alice_conn = connect_authorized(&mut host.app, &mut alice);
    let bob_conn = connect_authorized(&mut host.app, &mut bob);
    assert_ne!(alice_conn, bob_conn);
    assert_eq!(
        *host.app.world().resource::<AuthMethod>(),
        AuthMethod::ProtocolCheck
    );
    let (alice_observer, bob_observer) = {
        let authority = host.app.world().resource::<ProjectionAuthority>();
        (
            authority.observer_for(alice_conn).unwrap(),
            authority.observer_for(bob_conn).unwrap(),
        )
    };
    assert_ne!(alice_observer, bob_observer, "每连接必须对应独立观察者");

    // 未订阅时目录为空，先握手目录再允许帧。
    pump(&mut host.app, &mut [&mut alice, &mut bob]);
    assert!(client_entity(&alice, stable).is_none());
    assert!(client_entity(&bob, stable).is_none());
    assert_eq!(client_projection(&alice).observer(), Some(alice_observer));
    assert_eq!(client_projection(&bob).observer(), Some(bob_observer));
    assert_eq!(
        client_session(&alice),
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .session_for(alice_conn)
    );
    assert_eq!(
        client_session(&bob),
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .session_for(bob_conn)
    );
    assert!(client_projection(&alice).catalog().is_some());
    assert!(client_projection(&bob).catalog().is_some());

    // 非授权连接 Entity 不能用于服务端授权之外的伪绑定。
    let ghost = host.app.world_mut().spawn_empty().id();
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(alice_conn, stable));
        assert!(authority.subscribe_client(bob_conn, stable));
        assert!(authority.set_owner(stable, Some(alice_conn)));
        assert!(!authority.subscribe_client(ghost, stable));
        assert!(!authority.set_owner(stable, Some(ghost)));
    }

    for _ in 0..16 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        let alice_ready = client_entity(&alice, stable).is_some();
        let bob_ready = client_entity(&bob, stable).is_some();
        if alice_ready && bob_ready {
            break;
        }
    }

    let alice_initial = client_entity(&alice, stable).expect("Alice 收到温控实体");
    let bob_initial = client_entity(&bob, stable).expect("Bob 收到温控实体");
    assert_eq!(alice_initial.generation.get(), 1);
    assert_eq!(bob_initial.generation.get(), 1);

    let alice_thermal = thermal(&alice_initial).unwrap();
    assert_eq!(
        replication(alice_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert_eq!(
        replication(alice_thermal, "target_mc").unwrap().value,
        ProjectedValue::I32(20500)
    );
    assert_close(
        presentation(alice_thermal, "temperature_c").unwrap().value,
        20.0,
    );
    assert_close(
        presentation(alice_thermal, "setpoint_c").unwrap().value,
        20.5,
    );
    assert!(alice_initial
        .components
        .iter()
        .all(|component| component.component != "lab:heater"));

    let bob_thermal = thermal(&bob_initial).unwrap();
    assert_eq!(
        replication(bob_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20000)
    );
    assert!(replication(bob_thermal, "target_mc").is_none());
    assert!(presentation(bob_thermal, "setpoint_c").is_none());
    assert_close(
        presentation(bob_thermal, "temperature_c").unwrap().value,
        20.0,
    );

    assert!(client_projection(&alice)
        .catalog()
        .unwrap()
        .fields
        .iter()
        .any(|field| field.field_id == FieldId::new(2)));
    assert!(client_projection(&bob)
        .catalog()
        .unwrap()
        .fields
        .iter()
        .all(|field| field.field_id != FieldId::new(2)));

    // 真实动态字段变化经逐连接帧送达。
    write_current(&mut host, 20250);
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        let alice_updated = client_entity(&alice, stable)
            .and_then(|entity| thermal(&entity).map(|component| component.clone()))
            .and_then(|component| replication(&component, "current_mc").map(|field| field.value))
            == Some(ProjectedValue::I32(20250));
        let bob_updated = client_entity(&bob, stable)
            .and_then(|entity| thermal(&entity).map(|component| component.clone()))
            .and_then(|component| replication(&component, "current_mc").map(|field| field.value))
            == Some(ProjectedValue::I32(20250));
        if alice_updated && bob_updated {
            break;
        }
    }
    for client in [&alice, &bob] {
        let entity = client_entity(client, stable).unwrap();
        let component = thermal(&entity).unwrap();
        assert_eq!(
            replication(component, "current_mc").unwrap().value,
            ProjectedValue::I32(20250)
        );
        assert_close(
            presentation(component, "temperature_c").unwrap().value,
            20.25,
        );
    }

    let alice_status_before = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .unwrap();
    let bob_status_before = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(bob_conn)
        .unwrap();

    // 不改变任何温度值，仅转移所有权：两端都必须先收到新目录，再收到新代次帧。
    assert!(host
        .app
        .world_mut()
        .resource_mut::<ProjectionAuthority>()
        .set_owner(stable, Some(bob_conn)));

    for _ in 0..16 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        let alice_revoked = client_entity(&alice, stable).is_some_and(|entity| {
            let component = thermal(&entity).unwrap();
            replication(component, "target_mc").is_none()
                && presentation(component, "setpoint_c").is_none()
        });
        let bob_granted = client_entity(&bob, stable).is_some_and(|entity| {
            let component = thermal(&entity).unwrap();
            replication(component, "target_mc").is_some()
                && presentation(component, "setpoint_c").is_some()
        });
        if alice_revoked && bob_granted {
            break;
        }
    }

    let alice_after = client_entity(&alice, stable).expect("Alice 仍订阅温控实体");
    let bob_after = client_entity(&bob, stable).expect("Bob 仍订阅温控实体");
    assert!(alice_after.generation > alice_initial.generation);
    assert!(bob_after.generation > bob_initial.generation);

    let alice_thermal = thermal(&alice_after).unwrap();
    assert_eq!(
        replication(alice_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20250)
    );
    assert!(replication(alice_thermal, "target_mc").is_none());
    assert!(presentation(alice_thermal, "setpoint_c").is_none());

    let bob_thermal = thermal(&bob_after).unwrap();
    assert_eq!(
        replication(bob_thermal, "current_mc").unwrap().value,
        ProjectedValue::I32(20250)
    );
    assert_eq!(
        replication(bob_thermal, "target_mc").unwrap().value,
        ProjectedValue::I32(20500)
    );
    assert_close(presentation(bob_thermal, "setpoint_c").unwrap().value, 20.5);

    assert!(client_projection(&alice)
        .catalog()
        .unwrap()
        .fields
        .iter()
        .all(|field| field.field_id != FieldId::new(2)));
    assert!(client_projection(&bob)
        .catalog()
        .unwrap()
        .fields
        .iter()
        .any(|field| field.field_id == FieldId::new(2)));

    let alice_status_after = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .unwrap();
    let bob_status_after = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(bob_conn)
        .unwrap();
    assert!(
        alice_status_after.handshakes_sent > alice_status_before.handshakes_sent,
        "撤权后必须刷新目录"
    );
    assert!(
        bob_status_after.handshakes_sent > bob_status_before.handshakes_sent,
        "授权转移后必须刷新目录"
    );
    assert_eq!(
        client_projection(&alice).resync_requests_sent(),
        0,
        "目录必须先于帧到达"
    );
    assert_eq!(client_projection(&bob).resync_requests_sent(), 0);
}

#[test]
fn disconnect_reconnect_cleans_observer_and_rebuilds_without_old_state() {
    let mut host = server_app();
    let stable = host.stable;
    let mut alice = default_client_app();
    let mut bob = default_client_app();

    let alice_conn = connect_authorized(&mut host.app, &mut alice);
    let old_bob_conn = connect_authorized(&mut host.app, &mut bob);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(alice_conn, stable));
        assert!(authority.subscribe_client(old_bob_conn, stable));
        assert!(authority.set_owner(stable, Some(old_bob_conn)));
    }

    for _ in 0..16 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        if client_entity(&alice, stable).is_some() && client_entity(&bob, stable).is_some() {
            break;
        }
    }
    let alice_before_disconnect = client_entity(&alice, stable).expect("Alice 初始投影");
    let old_session = client_session(&bob).expect("Bob 已握手");
    let old_observer = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(old_bob_conn)
        .unwrap();

    host.app.disconnect_client(&mut bob);
    pump(&mut host.app, &mut [&mut alice]);

    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(old_bob_conn)
        .is_none());
    assert_eq!(
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .connection_count(),
        1
    );
    assert!(client_projection(&bob).observer().is_none());
    assert!(client_projection(&bob).state().is_none());
    assert!(client_projection(&bob).catalog().is_none());
    assert!(client_entity(&bob, stable).is_none());

    // 无关客户端状态不因另一方断线被清空。
    let alice_after_disconnect = client_entity(&alice, stable).expect("Alice 保持独立基线");
    assert_eq!(alice_after_disconnect.id, alice_before_disconnect.id);
    assert!(thermal(&alice_after_disconnect).is_some());

    // 同一 Bob 应用重连：服务器分配新连接/新观察者/新会话，不继承旧订阅或所有权。
    let new_bob_conn = connect_authorized(&mut host.app, &mut bob);
    assert_ne!(new_bob_conn, old_bob_conn);
    let new_observer = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(new_bob_conn)
        .unwrap();
    assert_ne!(new_observer, old_observer);

    for _ in 0..8 {
        pump(&mut host.app, &mut [&mut bob]);
        if client_session(&bob).is_some()
            && client_projection(&bob).observer() == Some(new_observer)
            && client_projection(&bob).catalog().is_some()
        {
            break;
        }
    }
    assert_eq!(client_projection(&bob).observer(), Some(new_observer));
    let new_session = client_session(&bob).expect("重连后完成新握手");
    assert_ne!(new_session, old_session);

    // 会话中途的绑定替换与旧绑定重放必须被拒绝，且不改变当前已绑定基线。
    bob.world_mut().write_message(ProjectionDownstream::Bind {
        observer: old_observer.get(),
        session: old_session.get(),
    });
    bob.world_mut().write_message(ProjectionDownstream::Bind {
        observer: new_observer.get(),
        session: new_session.get().saturating_add(1000),
    });
    bob.world_mut().write_message(ProjectionDownstream::Bind {
        observer: new_observer.get().saturating_add(1000),
        session: new_session.get().saturating_add(1000),
    });
    bob.update();
    assert_eq!(client_projection(&bob).observer(), Some(new_observer));
    assert_eq!(client_session(&bob), Some(new_session));
    assert!(client_projection(&bob).last_error().is_some());

    assert!(client_entity(&bob, stable).is_none());
    assert!(client_projection(&bob).catalog().unwrap().fields.is_empty());

    // 只有服务器重新授权订阅/所有权后，新会话才收到全新代次快照。
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(new_bob_conn, stable));
        assert!(authority.set_owner(stable, Some(new_bob_conn)));
    }
    for _ in 0..16 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        let bob_ready = client_entity(&bob, stable).is_some_and(|entity| {
            let component = thermal(&entity).unwrap();
            replication(component, "target_mc").is_some()
                && presentation(component, "setpoint_c").is_some()
        });
        if bob_ready {
            break;
        }
    }
    let bob_rebuilt = client_entity(&bob, stable).expect("重连并重新授权后收到实体");
    assert_eq!(
        bob_rebuilt.generation.get(),
        1,
        "新会话不继承旧会话的代次墓碑"
    );
    let component = thermal(&bob_rebuilt).unwrap();
    assert_eq!(
        replication(component, "target_mc").unwrap().value,
        ProjectedValue::I32(20500)
    );
    assert_close(presentation(component, "setpoint_c").unwrap().value, 20.5);
}

#[test]
fn wrong_protocol_identity_is_never_authorized_or_bound() {
    let mut host = server_app();
    let stable = host.stable;
    let mut good = default_client_app();
    let good_conn = connect_authorized(&mut host.app, &mut good);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(good_conn, stable));
    }

    // 不同固定步长会改变 Replicon 协议哈希；默认 ProtocolCheck 必须拒绝授权。
    let mut wrong = client_app(
        Duration::from_millis(25),
        game_engine::net::ProjectionNetConfig::default(),
    );
    assert_ne!(
        *host.app.world().resource::<ProtocolHash>(),
        *wrong.world().resource::<ProtocolHash>()
    );
    host.app.connect_client(&mut wrong);
    let wrong_conn = **wrong.world().resource::<TestClientEntity>();

    assert!(
        host.app
            .world()
            .get::<AuthorizedClient>(wrong_conn)
            .is_none(),
        "错误协议身份不得插入 AuthorizedClient"
    );
    assert!(
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .observer_for(wrong_conn)
            .is_none(),
        "未授权连接不得绑定投影观察者"
    );
    assert!(host
        .app
        .world()
        .resource::<Messages<DisconnectRequest>>()
        .iter_current_update_messages()
        .any(|request| request.client == wrong_conn));
    assert!(wrong
        .world()
        .resource::<ProjectionClient>()
        .observer()
        .is_none());
    assert!(wrong
        .world()
        .resource::<ProjectionClient>()
        .state()
        .is_none());
    assert_eq!(
        wrong
            .world()
            .resource::<ProjectionClient>()
            .handshakes_received(),
        0
    );

    // 未收到服务器绑定前注入的数据字节必须被拒绝，不能建立会话/目录。
    wrong
        .world_mut()
        .write_message(ProjectionDownstream::Bytes {
            tick: 0,
            bytes: vec![0xde, 0xad, 0xbe, 0xef],
        });
    wrong.update();
    assert!(wrong
        .world()
        .resource::<ProjectionClient>()
        .observer()
        .is_none());
    assert!(wrong
        .world()
        .resource::<ProjectionClient>()
        .state()
        .is_none());
    assert!(wrong
        .world()
        .resource::<ProjectionClient>()
        .last_error()
        .is_some());

    // 固定步长运行中被改动也会被协议锁恢复为协商值。
    wrong
        .world_mut()
        .resource_mut::<Time<Fixed>>()
        .set_timestep(Duration::from_millis(40));
    wrong.update();
    assert_eq!(
        wrong.world().resource::<Time<Fixed>>().timestep(),
        Duration::from_millis(25)
    );

    // 合法客户端仍可正常接收。
    for _ in 0..16 {
        pump(&mut host.app, &mut [&mut good]);
        if client_entity(&good, stable).is_some() {
            break;
        }
    }
    assert!(client_entity(&good, stable).is_some());
    host.app.disconnect_client(&mut wrong);
}

#[test]
fn client_resync_and_backlog_rebuild_only_affect_own_connection() {
    let config = game_engine::net::ProjectionNetConfig {
        max_wire_bytes: MAX_WIRE_BYTES,
        max_pending_frames: 2,
        max_pending_bytes: MAX_WIRE_BYTES.saturating_mul(2),
    };
    let mut host = server_app_with_config(config);
    let stable = host.stable;
    let mut alice = client_app(FIXED_STEP, config);
    let mut bob = client_app(FIXED_STEP, config);

    let alice_conn = connect_authorized(&mut host.app, &mut alice);
    let bob_conn = connect_authorized(&mut host.app, &mut bob);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(alice_conn, stable));
        assert!(authority.subscribe_client(bob_conn, stable));
        assert!(authority.set_owner(stable, Some(alice_conn)));
    }
    for _ in 0..20 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
        if client_entity(&alice, stable).is_some() && client_entity(&bob, stable).is_some() {
            break;
        }
    }
    assert!(client_entity(&alice, stable).is_some());
    assert!(client_entity(&bob, stable).is_some());
    // 让积压/心跳稳定，记录基线。
    for _ in 0..4 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
    }

    let alice_before = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .unwrap();
    let bob_before = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(bob_conn)
        .unwrap();

    // Bob 单独请求重同步：服务器只重建 Bob 的目录与全量帧。
    let bob_session = client_session(&bob).expect("Bob 已握手").get();
    let _ = bob
        .world_mut()
        .write_message(ProjectionUpstream::RequestResync {
            session: Some(bob_session),
        });
    for _ in 0..8 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
    }
    let alice_after_resync = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .unwrap();
    let bob_after_resync = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(bob_conn)
        .unwrap();
    assert_eq!(bob_after_resync.resync_requests_received, 1);
    assert!(
        bob_after_resync.resyncs_sent > bob_before.resyncs_sent,
        "重同步请求只重建请求连接"
    );
    assert!(
        bob_after_resync.handshakes_sent > bob_before.handshakes_sent,
        "重同步先重发目录"
    );
    assert_eq!(
        alice_after_resync.resyncs_sent, alice_before.resyncs_sent,
        "另一连接的帧流不得被 Bob 的重同步扰动"
    );
    assert_eq!(
        alice_after_resync.handshakes_sent, alice_before.handshakes_sent,
        "另一连接的目录不得被 Bob 的重同步扰动"
    );
    assert_eq!(alice_after_resync.resync_requests_received, 0);
    assert!(client_entity(&alice, stable).is_some());
    assert!(client_entity(&bob, stable).is_some());
    assert_eq!(client_projection(&alice).last_error(), None);
    assert_eq!(client_projection(&bob).last_error(), None);

    let bob_handshakes_before_backlog = client_projection(&bob).handshakes_received();
    let bob_frames_before_backlog = client_projection(&bob).frames_applied();
    let bob_acks_before_backlog = client_projection(&bob).acks_sent();

    // 不交换 ACK 连续推进固定步：单连接未确认积压达到上限后丢弃旧积压并全量重建。
    let rebuild_before = bob_after_resync.backlog_rebuilds;
    let mut during_backlog = bob_after_resync.clone();
    for _ in 0..8 {
        host.app.update();
        during_backlog = host
            .app
            .world()
            .resource::<ProjectionAuthority>()
            .connection_status(bob_conn)
            .unwrap();
        assert!(
            during_backlog.pending_frames <= config.max_pending_frames,
            "未确认帧数量必须严格有界"
        );
        assert!(
            during_backlog.pending_bytes <= config.max_pending_bytes,
            "未确认帧字节必须严格有界"
        );
        if during_backlog.backlog_rebuilds > rebuild_before {
            break;
        }
    }
    assert!(
        during_backlog.backlog_rebuilds > rebuild_before,
        "积压超限后应触发全量重建"
    );
    // 全量重建与目录刷新在同一 PostUpdate 内完成，resync_pending 只是瞬态标志；
    // 以持久计数器核对同帧重建确实重发目录与 FullResync。
    assert!(during_backlog.resyncs_sent > bob_after_resync.resyncs_sent);
    assert!(during_backlog.handshakes_sent > bob_after_resync.handshakes_sent);

    // 重建后写入最新权威值，留足收包与 ACK 往返的帧数。
    write_current(&mut host, 21234);
    for _ in 0..8 {
        pump(&mut host.app, &mut [&mut alice, &mut bob]);
    }
    let recovered = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(bob_conn)
        .unwrap();
    assert!(recovered.acks_applied > during_backlog.acks_applied);
    let bob_recovered = client_entity(&bob, stable).expect("Bob 积压重建后仍有实体");
    let component = thermal(&bob_recovered).unwrap();
    assert_eq!(
        replication(component, "current_mc").unwrap().value,
        ProjectedValue::I32(21234)
    );
    assert!(client_projection(&bob).handshakes_received() > bob_handshakes_before_backlog);
    assert!(client_projection(&bob).frames_applied() > bob_frames_before_backlog);
    assert!(client_projection(&bob).acks_sent() > bob_acks_before_backlog);
    assert_eq!(client_projection(&bob).last_error(), None);
    let alice_recovered = client_entity(&alice, stable).expect("Alice 积压重建后仍有实体");
    let alice_component = thermal(&alice_recovered).unwrap();
    assert_eq!(
        replication(alice_component, "current_mc").unwrap().value,
        ProjectedValue::I32(21234)
    );
}

#[test]
fn projection_publish_set_is_exported_from_net() {
    fn assert_system_set<T: SystemSet>() {}
    assert_system_set::<ProjectionPublish>();
}

#[test]
fn deferred_projection_never_emits_revoked_old_authorization_before_post_update() {
    let mut host = server_app();
    host.app
        .world_mut()
        .insert_resource(DeferProjectionUntilPostUpdate);
    let stable = host.stable;
    let mut alice = default_client_app();
    let conn = connect_authorized(&mut host.app, &mut alice);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(conn, stable));
        assert!(authority.set_owner(stable, Some(conn)));
    }
    host.app.insert_resource(DeferredRevokeProbe {
        stable,
        saw_outbound: false,
        done: false,
    });
    host.app
        .add_systems(Update, probe_outbound_and_revoke_owner);

    // FixedPostUpdate 只记录待发布固定步，Update 中撤权后 PostUpdate 才发布最新授权。
    host.app.update();
    let probe = host.app.world().resource::<DeferredRevokeProbe>();
    assert!(probe.done);
    assert!(
        !probe.saw_outbound,
        "延迟模式 FixedPostUpdate 不得在 AoI/撤权前入队旧授权数据"
    );
    host.app.exchange_with_client(&mut alice);
    alice.update();

    let entity = client_entity(&alice, stable).expect("订阅实体仍可见");
    let component = thermal(&entity).unwrap();
    assert!(
        replication(component, "target_mc").is_none(),
        "旧所有者授权数据零出站"
    );
    assert!(presentation(component, "setpoint_c").is_none());
    assert!(replication(component, "current_mc").is_some());
    host.app.disconnect_client(&mut alice);
}

#[test]
fn deferred_projection_merges_same_frame_fixed_steps_into_one_publish() {
    let mut host = server_app();
    host.app
        .world_mut()
        .insert_resource(DeferProjectionUntilPostUpdate);
    let mut alice = default_client_app();
    let conn = connect_authorized(&mut host.app, &mut alice);
    for _ in 0..3 {
        pump(&mut host.app, &mut [&mut alice]);
    }
    let frames_before = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(conn)
        .unwrap()
        .frames_sent;
    host.app
        .world_mut()
        .insert_resource(TimeUpdateStrategy::FixedTimesteps(3));

    host.app.update();
    let frames_after = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(conn)
        .unwrap()
        .frames_sent;
    assert_eq!(
        frames_after,
        frames_before.saturating_add(1),
        "同帧多个固定步必须合并为一次最新完整步发布"
    );

    host.app.exchange_with_client(&mut alice);
    alice.update();
    let samples: Vec<ProjectionSample> = alice
        .world()
        .resource::<Messages<ProjectionSample>>()
        .iter_current_update_messages()
        .cloned()
        .collect();
    assert_eq!(samples.len(), 1, "合并步只产生一个完整帧样本");
    assert!(samples[0].tick > 0);
    host.app.disconnect_client(&mut alice);
}

#[test]
fn deferred_projection_fault_discards_pending_step_and_disconnects() {
    let mut host = server_app();
    host.app
        .world_mut()
        .insert_resource(DeferProjectionUntilPostUpdate);
    host.app
        .world_mut()
        .insert_resource(SimulationState::default());
    let stable = host.stable;
    let mut alice = default_client_app();
    let conn = connect_authorized(&mut host.app, &mut alice);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(conn, stable));
        assert!(authority.set_owner(stable, Some(conn)));
    }
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut alice]);
        if client_entity(&alice, stable).is_some() {
            break;
        }
    }
    let frames_before = client_projection(&alice).frames_applied();
    host.app.insert_resource(DeferredFaultProbe {
        saw_outbound: false,
        done: false,
    });
    host.app
        .add_systems(Update, probe_outbound_and_fail_simulation);

    host.app.update();
    let probe = host.app.world().resource::<DeferredFaultProbe>();
    assert!(probe.done);
    assert!(
        !probe.saw_outbound,
        "FixedPostUpdate 延迟阶段不得先入队半成品/旧授权数据"
    );
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(conn)
        .is_none());
    assert!(host
        .app
        .world()
        .resource::<Messages<DisconnectRequest>>()
        .iter_current_update_messages()
        .any(|request| request.client == conn));

    host.app.exchange_with_client(&mut alice);
    alice.update();
    assert_eq!(
        client_projection(&alice).frames_applied(),
        frames_before,
        "故障后不得再发布待处理固定步数据"
    );
    for _ in 0..3 {
        host.app.update();
    }
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(conn)
        .is_none());
    host.app.disconnect_client(&mut alice);
}

#[test]
fn simulation_fault_disconnects_isolates_and_blocks_rebind() {
    let mut host = server_app();
    host.app
        .world_mut()
        .insert_resource(SimulationState::default());
    let stable = host.stable;
    let mut alice = default_client_app();
    let conn = connect_authorized(&mut host.app, &mut alice);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(conn, stable));
        assert!(authority.set_owner(stable, Some(conn)));
    }
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut alice]);
        if client_entity(&alice, stable).is_some() {
            break;
        }
    }
    assert!(client_entity(&alice, stable).is_some());

    host.app
        .world_mut()
        .resource_mut::<SimulationState>()
        .fail_host("projection fault regression");
    host.app.update();
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(conn)
        .is_none());
    assert_eq!(
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .connection_count(),
        0
    );
    assert!(host.app.world().get::<ConnectedClient>(conn).is_some());
    assert!(
        host.app
            .world()
            .resource::<Messages<DisconnectRequest>>()
            .iter_current_update_messages()
            .any(|request| request.client == conn),
        "故障时必须请求断开并隔离现有连接"
    );

    // 同一连接在故障未恢复前不得重绑。
    for _ in 0..4 {
        host.app.update();
    }
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(conn)
        .is_none());

    // 即使真实重连，故障仍存在时新连接也不得发布半成品/被绑定。
    host.app.disconnect_client(&mut alice);
    host.app.connect_client(&mut alice);
    let new_conn = **alice.world().resource::<TestClientEntity>();
    assert_ne!(new_conn, conn);
    for _ in 0..4 {
        pump(&mut host.app, &mut [&mut alice]);
    }
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(new_conn)
        .is_none());
    assert!(client_projection(&alice).observer().is_none());
    host.app.disconnect_client(&mut alice);
}

#[test]
fn paused_simulation_still_publishes_authorization_revocation() {
    let mut host = server_app();
    host.app
        .world_mut()
        .insert_resource(SimulationState::default());
    host.app
        .world_mut()
        .resource_mut::<SimulationState>()
        .pause();
    let stable = host.stable;
    let mut alice = default_client_app();
    let conn = connect_authorized(&mut host.app, &mut alice);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(conn, stable));
        assert!(authority.set_owner(stable, Some(conn)));
    }
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut alice]);
        let ready = client_entity(&alice, stable).is_some_and(|entity| {
            thermal(&entity).is_some_and(|component| {
                replication(component, "target_mc").is_some()
                    && presentation(component, "setpoint_c").is_some()
            })
        });
        if ready {
            break;
        }
    }
    assert!(client_entity(&alice, stable).is_some_and(|entity| {
        thermal(&entity).is_some_and(|component| {
            replication(component, "target_mc").is_some()
                && presentation(component, "setpoint_c").is_some()
        })
    }));

    assert!(host.app.world().resource::<SimulationState>().is_paused());
    assert!(host
        .app
        .world_mut()
        .resource_mut::<ProjectionAuthority>()
        .set_owner(stable, None));
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut alice]);
        let revoked = client_entity(&alice, stable).is_some_and(|entity| {
            thermal(&entity).is_some_and(|component| {
                replication(component, "target_mc").is_none()
                    && presentation(component, "setpoint_c").is_none()
            })
        });
        if revoked {
            break;
        }
    }
    let entity = client_entity(&alice, stable).expect("暂停时仍保留订阅实体");
    let component = thermal(&entity).unwrap();
    assert!(replication(component, "target_mc").is_none());
    assert!(presentation(component, "setpoint_c").is_none());
    assert_eq!(
        host.app.world().resource::<SimulationState>().tick(),
        0,
        "暂停期间撤权刷新不得推进权威 tick"
    );
}

#[test]
fn lost_authorization_requests_disconnect_and_blocks_rebind_until_reconnect() {
    let mut host = server_app();
    let stable = host.stable;
    let mut bob = default_client_app();
    let old_conn = connect_authorized(&mut host.app, &mut bob);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(old_conn, stable));
        assert!(authority.set_owner(stable, Some(old_conn)));
    }
    for _ in 0..12 {
        pump(&mut host.app, &mut [&mut bob]);
        if client_entity(&bob, stable).is_some() {
            break;
        }
    }
    assert!(client_entity(&bob, stable).is_some());
    let old_observer = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(old_conn)
        .unwrap();
    let old_session = client_session(&bob).expect("Bob 已握手");

    // 保持 ConnectedClient，仅撤回 AuthorizedClient：必须请求断开而非静默移除绑定。
    host.app
        .world_mut()
        .entity_mut(old_conn)
        .remove::<AuthorizedClient>();
    host.app.update();
    assert!(host.app.world().get::<ConnectedClient>(old_conn).is_some());
    assert!(host.app.world().get::<AuthorizedClient>(old_conn).is_none());
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(old_conn)
        .is_none());
    assert!(
        host.app
            .world()
            .resource::<Messages<DisconnectRequest>>()
            .iter_current_update_messages()
            .any(|request| request.client == old_conn),
        "授权撤回但连接仍在时必须请求底层断开"
    );

    // 真实重连前即使恢复授权，也不能在同一连接实体上重绑新观察者。
    host.app
        .world_mut()
        .entity_mut(old_conn)
        .insert(AuthorizedClient);
    for _ in 0..4 {
        host.app.update();
    }
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(old_conn)
        .is_none());
    assert_eq!(
        host.app
            .world()
            .resource::<ProjectionAuthority>()
            .connection_count(),
        0
    );

    // 真正断线重连：客户端清理旧绑定，新连接获得新观察者/会话与新握手。
    host.app.disconnect_client(&mut bob);
    assert!(client_projection(&bob).observer().is_none());
    assert!(client_projection(&bob).state().is_none());
    let new_conn = connect_authorized(&mut host.app, &mut bob);
    assert_ne!(new_conn, old_conn);
    let new_observer = host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .observer_for(new_conn)
        .unwrap();
    assert_ne!(new_observer, old_observer);
    for _ in 0..8 {
        pump(&mut host.app, &mut [&mut bob]);
        if client_session(&bob).is_some()
            && client_projection(&bob).observer() == Some(new_observer)
        {
            break;
        }
    }
    assert_eq!(client_projection(&bob).observer(), Some(new_observer));
    let new_session = client_session(&bob).expect("重连后完成新握手");
    assert_ne!(new_session, old_session);
    assert!(
        client_entity(&bob, stable).is_none(),
        "重连不得继承旧授权历史"
    );
}

#[test]
fn render_frame_samples_are_bounded_and_keep_latest_ticks() {
    let mut host = server_app();
    let mut alice = default_client_app();
    let _conn = connect_authorized(&mut host.app, &mut alice);
    for _ in 0..4 {
        pump(&mut host.app, &mut [&mut alice]);
    }

    // 服务器连续推进多个固定步但客户端整帧才更新一次：样本必须按渲染帧有界。
    for _ in 0..24 {
        host.app.update();
    }
    host.app.exchange_with_client(&mut alice);
    alice.update();
    let samples: Vec<ProjectionSample> = alice
        .world()
        .resource::<Messages<ProjectionSample>>()
        .iter_current_update_messages()
        .cloned()
        .collect();
    assert!(!samples.is_empty());
    assert!(
        samples.len() <= MAX_PROJECTION_SAMPLES_PER_FRAME,
        "单渲染帧不得保留无界完整 ProjectionSample"
    );
    for pair in samples.windows(2) {
        assert!(
            pair[0].tick < pair[1].tick,
            "同一 tick 必须合并，保留样本按 tick 递增"
        );
    }
}

#[test]
fn over_128_subjects_chunked_frame_acks_and_samples_once() {
    let mut host = server_app();
    let mut subjects = vec![host.stable];
    for _ in 1..130 {
        let (_entity, stable) = host
            .dynamic
            .spawn_from_prototype(host.app.world_mut(), "lab:incubator")
            .expect("生成额外温控主体");
        subjects.push(stable);
    }
    let mut alice = default_client_app();
    let alice_conn = connect_authorized(&mut host.app, &mut alice);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        for &stable in &subjects {
            assert!(authority.subscribe_client(alice_conn, stable));
        }
        assert!(authority.set_owner(subjects[0], Some(alice_conn)));
    }

    let mut chunked_sample = None;
    for _ in 0..24 {
        pump(&mut host.app, &mut [&mut alice]);
        let samples: Vec<ProjectionSample> = alice
            .world()
            .resource::<Messages<ProjectionSample>>()
            .iter_current_update_messages()
            .cloned()
            .collect();
        if let Some(sample) = samples
            .into_iter()
            .find(|sample| sample.state.entities().count() == subjects.len())
        {
            chunked_sample = Some(sample);
            break;
        }
    }
    let sample = chunked_sample.expect(">128 主体必须经分片重组为完整帧样本");
    assert!(
        sample.tick > 0,
        "缺少 SimulationState 时必须使用固定步计数作为权威 tick"
    );
    assert_eq!(
        sample.catalog,
        client_projection(&alice)
            .catalog()
            .expect("已握手目录")
            .clone()
    );
    assert_eq!(
        client_projection(&alice).acks_sent(),
        client_projection(&alice).frames_applied(),
        "只有完整重组帧才确认一次"
    );
    assert_eq!(
        client_projection(&alice)
            .state()
            .expect("已绑定状态")
            .entities()
            .count(),
        subjects.len()
    );
}

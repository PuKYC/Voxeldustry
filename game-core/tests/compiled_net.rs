//! 真实 Replicon 双客户端 + 无空间 API4 温控夹具的网络集成验收。
//!
//! 覆盖显式 API4 服务器/副本装配、真实授权范围与唯一 `NetworkPlayer` owner 映射、
//! 撤权/转移/重复所有者在无固定步帧生效、`ClientBridge` 字段帧取用、原始隐私
//! 组件不被复制、副本不安装规则运行时，以及拒绝旧规则运行时混用。

#![cfg(feature = "net")]

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use bevy::{prelude::*, state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::{
    prelude::*,
    test_app::{ServerTestAppExt, TestClientEntity},
};
use game_core::{
    input::ReadOnlySession,
    net::{CompiledNetReplicaPlugin, CompiledNetServerPlugin, CompiledServerScope, NetworkPlayer},
    presentation::FieldFrame,
    privacy::ExactHealth,
    rules::{PreparedRules, RuleTick, SimulationRole},
    simulation_rules::{compile_survival_simulation, CompiledSurvivalHost},
    spec::ClientBridge,
};
use game_engine::{
    aoi::{AoIManager, AoIPlugin, AoiObserver},
    definition::{
        CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization,
        RuleCapabilities, StableTypeId,
    },
    dynamic::DynamicWorld,
    identity::StableEntityId,
    modding::{preflight_api4, ManifestInput},
    net::{
        DeferProjectionUntilPostUpdate, ProjectionAuthority, ProjectionClient, ProjectionNetConfig,
    },
    presentation::field_samples::FieldSampleConfig,
    sim::EngineSetPlugin,
    simulation::{self, state as sim_state, Budget, SimulationState},
    spatial::{Size, SpatialPlugin},
};

const ENGINE_MANIFEST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/engine/mod.json"
));
const ENGINE_IDENTITY: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/engine/data/identity.jsonc"
));
const LAB_MANIFEST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/lab/mod.json"
));
const LAB_COMPONENTS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/lab/data/components.jsonc"
));
const LAB_PROTOTYPES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/lab/data/prototypes.jsonc"
));
const LAB_RULES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/lab/rules/heat.jsonc"
));
const LAB_VIEWS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../game-engine/tests/fixtures/incubator/lab/views/thermal.jsonc"
));

const THERMAL: StableTypeId = StableTypeId::new(7001);
const HEATER: StableTypeId = StableTypeId::new(7002);

fn fixed_step() -> Duration {
    Duration::from_secs_f64(1.0 / 60.0)
}

fn compiled_with(rules: &str, views: &str) -> CompiledSimulation {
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
            &[DeclarationFile::new("lab", "rules/heat.jsonc", rules)],
            &[DeclarationFile::new("lab", "views/thermal.jsonc", views)],
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("温控夹具必须通过唯一装配入口")
}

fn compiled_incubator() -> CompiledSimulation {
    compiled_with(LAB_RULES, LAB_VIEWS)
}

struct ServerFixture {
    app: App,
    dynamic: DynamicWorld,
    entity: Entity,
    stable: StableEntityId,
    compiled: CompiledSimulation,
}

fn server_fixture() -> ServerFixture {
    server_fixture_with(compiled_incubator())
}

fn server_fixture_with(compiled: CompiledSimulation) -> ServerFixture {
    server_fixture_options(compiled, false, false)
}

fn aoi_server_fixture(compiled: CompiledSimulation) -> ServerFixture {
    server_fixture_options(compiled, true, true)
}

fn server_fixture_options(
    compiled: CompiledSimulation,
    aoi_world: bool,
    aoi_filter: bool,
) -> ServerFixture {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step()));
    if aoi_world {
        app.add_plugins((
            SpatialPlugin::<GlobalTransform, Size>::new(32.0),
            AoIPlugin::<GlobalTransform>::default(),
        ));
    }
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装真实 API4 规则运行时");
    let (entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("生成无空间温控实体");
    // 关闭加热规则条件，避免固定步改变测试中的温度值。
    dynamic
        .write_field(
            app.world_mut(),
            entity,
            HEATER,
            FieldId::new(1),
            FieldValue::Bool(false),
        )
        .expect("关闭加热规则条件");
    let plugin = CompiledNetServerPlugin::new(compiled.clone(), dynamic.clone());
    let plugin = if aoi_filter {
        plugin.with_aoi_filter()
    } else {
        plugin
    };
    app.add_plugins(plugin);
    app.finish();
    app.cleanup();
    ServerFixture {
        app,
        dynamic,
        entity,
        stable,
        compiled,
    }
}

struct ClientFixture {
    app: App,
    bridge: ClientBridge,
}

fn client_fixture(compiled: &CompiledSimulation) -> ClientFixture {
    client_fixture_with_hz(compiled, 60.0)
}

fn client_fixture_with_hz(compiled: &CompiledSimulation, hz: f64) -> ClientFixture {
    let bridge = ClientBridge::new(1);
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(Time::<Fixed>::from_hz(hz));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step()));
    app.add_plugins(CompiledNetReplicaPlugin::with_config(
        compiled.clone(),
        bridge.field_frame_slot(),
        ProjectionNetConfig::default(),
        FieldSampleConfig::default(),
        0,
    ));
    app.finish();
    app.cleanup();

    assert!(
        app.world().get_resource::<SimulationState>().is_none(),
        "副本不得安装 API4 规则运行时"
    );
    assert!(
        !app.is_plugin_added::<EngineSetPlugin>(),
        "副本不得安装规则调度插件"
    );
    assert!(
        !DynamicWorld::has_binding(app.world()),
        "副本不得绑定规则动态世界"
    );
    assert!(app.world().get_resource::<RuleTick>().is_none());
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    ClientFixture { app, bridge }
}

fn pump_clients(server: &mut App, clients: &mut [&mut App]) {
    server.update();
    for client in clients {
        server.exchange_with_client(&mut **client);
        client.update();
    }
}

fn pump_one(server: &mut App, client: &mut App) {
    let mut clients = [client];
    pump_clients(server, &mut clients);
}

fn connect_authorized(server: &mut App, client: &mut App) -> Entity {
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
        pump_one(server, client);
    }
    panic!("连接未在协议校验后绑定到投影观察者");
}

fn has_alias(frame: &FieldFrame, alias: &str) -> bool {
    frame
        .catalog
        .entries()
        .iter()
        .any(|entry| entry.alias == alias)
}

fn sample_value(frame: &FieldFrame, entity: StableEntityId, alias: &str) -> Option<f32> {
    let entry = frame
        .catalog
        .entries()
        .iter()
        .find(|entry| entry.alias == alias)?;
    frame
        .batch
        .samples
        .iter()
        .find(|sample| sample.entity == entity && sample.field == entry.short_id)
        .map(|sample| sample.value)
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "值 {actual} 应接近 {expected}"
    );
}

fn health_count(app: &mut App) -> usize {
    let world = app.world_mut();
    let mut query = world.query::<&ExactHealth>();
    query.iter(world).count()
}

fn replicon_app() -> App {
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

#[test]
fn two_clients_owner_uniqueness_revocation_without_fixed_step_and_bridge_frames() {
    let mut server = server_fixture();
    let stable = server.stable;
    let mut alice = client_fixture(&server.compiled);
    let mut bob = client_fixture(&server.compiled);

    let alice_conn = connect_authorized(&mut server.app, &mut alice.app);
    let bob_conn = connect_authorized(&mut server.app, &mut bob.app);
    assert_ne!(alice_conn, bob_conn);

    server.app.world_mut().entity_mut(server.entity).insert((
        NetworkPlayer { client: alice_conn },
        // 原始隐私组件留在服务器，但不得被编译网络装配静态复制。
        ExactHealth::full(3),
    ));
    {
        let mut scope = server.app.world_mut().resource_mut::<CompiledServerScope>();
        assert!(scope.allow(stable, alice_conn));
        assert!(scope.allow(stable, bob_conn));
    }

    let mut alice_frame: Option<Arc<FieldFrame>> = None;
    let mut bob_frame: Option<Arc<FieldFrame>> = None;
    for _ in 0..64 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        if let Some(frame) = alice.bridge.take_field_frame() {
            alice_frame = Some(frame);
        }
        if let Some(frame) = bob.bridge.take_field_frame() {
            bob_frame = Some(frame);
        }
        let alice_ready = alice_frame.as_ref().is_some_and(|frame| {
            has_alias(frame, "temperature_c") && has_alias(frame, "setpoint_c")
        });
        let bob_ready = bob_frame.as_ref().is_some_and(|frame| {
            has_alias(frame, "temperature_c") && !has_alias(frame, "setpoint_c")
        });
        if alice_ready && bob_ready {
            break;
        }
    }
    let alice_frame = alice_frame.expect("Alice 应收到经 ClientBridge 发布的字段帧");
    let bob_frame = bob_frame.expect("Bob 应收到经 ClientBridge 发布的字段帧");
    assert!(has_alias(&alice_frame, "temperature_c"));
    assert!(has_alias(&alice_frame, "setpoint_c"));
    close(
        sample_value(&alice_frame, stable, "setpoint_c").expect("owner 可见 setpoint_c"),
        20.5,
    );
    assert!(has_alias(&bob_frame, "temperature_c"));
    assert!(!has_alias(&bob_frame, "setpoint_c"));
    assert!(sample_value(&bob_frame, stable, "setpoint_c").is_none());

    for client in [&mut alice.app, &mut bob.app] {
        assert!(client.world().get_resource::<SimulationState>().is_none());
        assert!(!client.is_plugin_added::<EngineSetPlugin>());
        assert!(!DynamicWorld::has_binding(client.world()));
        assert_eq!(
            health_count(client),
            0,
            "ExactHealth 等原始隐私组件不得被静态复制到副本"
        );
    }

    // 动态字段更新经同一投影路径进入 ClientBridge 帧。
    server
        .dynamic
        .write_field(
            server.app.world_mut(),
            server.entity,
            THERMAL,
            FieldId::new(1),
            FieldValue::I32(20_400),
        )
        .expect("写入新温度");
    let mut updated = false;
    for _ in 0..8 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        let alice_latest = alice.bridge.take_field_frame().expect("Alice 更新帧");
        let bob_latest = bob.bridge.take_field_frame().expect("Bob 更新帧");
        let alice_value = sample_value(&alice_latest, stable, "temperature_c");
        let bob_value = sample_value(&bob_latest, stable, "temperature_c");
        if alice_value.is_some_and(|v| (v - 20.4).abs() < 1e-5)
            && bob_value.is_some_and(|v| (v - 20.4).abs() < 1e-5)
        {
            updated = true;
            break;
        }
    }
    assert!(updated, "动态温度更新应经字段帧送达两端");

    // 无固定步：仅转移所有者也必须先撤旧再授予，并在同一帧刷新字段帧。
    server
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    alice
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    bob.app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    let tick_before = sim_state(server.app.world()).expect("API4 模拟状态").tick();
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(NetworkPlayer { client: bob_conn });
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 模拟状态").tick(),
        tick_before,
        "无固定步帧不得推进权威 tick"
    );
    let alice_revoked = alice.bridge.take_field_frame().expect("Alice 撤权帧");
    let bob_owner = bob.bridge.take_field_frame().expect("Bob 授权帧");
    assert!(has_alias(&alice_revoked, "temperature_c"));
    assert!(!has_alias(&alice_revoked, "setpoint_c"));
    assert!(has_alias(&bob_owner, "temperature_c"));
    assert!(has_alias(&bob_owner, "setpoint_c"));

    // 重复 NetworkPlayer 指向同一客户端：禁止授予 owner，撤销其旧 owner 字段。
    let duplicate = server
        .app
        .world_mut()
        .spawn(NetworkPlayer { client: bob_conn })
        .id();
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 模拟状态").tick(),
        tick_before,
        "重复所有权撤权也不得依赖固定步"
    );
    let bob_duplicate = bob.bridge.take_field_frame().expect("Bob 重复所有权帧");
    assert!(has_alias(&bob_duplicate, "temperature_c"));
    assert!(
        !has_alias(&bob_duplicate, "setpoint_c"),
        "重复 NetworkPlayer 必须撤销 owner 字段"
    );
    server.app.world_mut().despawn(duplicate);
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    let bob_restored = bob.bridge.take_field_frame().expect("Bob 恢复 owner 帧");
    assert!(
        has_alias(&bob_restored, "setpoint_c"),
        "移除重复映射后应重新授予唯一可信 owner"
    );

    // 取消授权范围：撤旧订阅后两端不再保留实体字段。
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .clear(server.stable));
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 模拟状态").tick(),
        tick_before
    );
    for bridge in [&alice.bridge, &bob.bridge] {
        let frame = bridge.take_field_frame().expect("取消授权帧");
        assert!(
            frame.catalog.entries().is_empty(),
            "取消授权后目录不得保留旧字段"
        );
        assert!(frame.batch.samples.is_empty());
    }
    for client in [&alice.app, &bob.app] {
        let state = client
            .world()
            .resource::<ProjectionClient>()
            .state()
            .expect("副本投影状态仍存在");
        assert!(
            state.entity(stable).is_none(),
            "取消订阅后副本不得保留旧实体投影"
        );
    }
}

fn pump_until_alias(server: &mut App, client: &mut ClientFixture, alias: &str) -> Arc<FieldFrame> {
    let mut latest = None;
    for _ in 0..64 {
        pump_one(server, &mut client.app);
        if let Some(frame) = client.bridge.take_field_frame() {
            latest = Some(frame);
        }
        if latest.as_ref().is_some_and(|frame| has_alias(frame, alias)) {
            break;
        }
    }
    let frame = latest.expect("应经 ClientBridge 收到字段帧");
    assert!(has_alias(&frame, alias), "字段帧缺少 {alias}");
    frame
}

#[test]
fn aoi_filter_intersects_scope_and_unique_network_player_without_expanding() {
    let compiled = compiled_incubator();
    let mut server = aoi_server_fixture(compiled.clone());
    let stable = server.stable;
    // 目标实体同时是 Alice 的唯一 NetworkPlayer 观察者，自身也在 scope 中。
    server.app.world_mut().entity_mut(server.entity).insert((
        Transform::from_translation(Vec3::ZERO),
        GlobalTransform::from_translation(Vec3::ZERO),
        Size(None),
        AoiObserver::new(15.0),
    ));
    let bob_observer = server
        .app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::ZERO),
            GlobalTransform::from_translation(Vec3::ZERO),
            Size(None),
            AoiObserver::new(15.0),
        ))
        .id();

    let mut alice = client_fixture(&server.compiled);
    let mut bob = client_fixture(&server.compiled);
    let alice_conn = connect_authorized(&mut server.app, &mut alice.app);
    let bob_conn = connect_authorized(&mut server.app, &mut bob.app);
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(NetworkPlayer { client: alice_conn });
    server
        .app
        .world_mut()
        .entity_mut(bob_observer)
        .insert(NetworkPlayer { client: bob_conn });
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(stable, alice_conn));

    let mut alice_frame = None;
    let mut bob_frame = None;
    for _ in 0..64 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        if let Some(frame) = alice.bridge.take_field_frame() {
            alice_frame = Some(frame);
        }
        if let Some(frame) = bob.bridge.take_field_frame() {
            bob_frame = Some(frame);
        }
        if alice_frame
            .as_ref()
            .is_some_and(|frame| has_alias(frame, "setpoint_c"))
        {
            break;
        }
    }
    let alice_initial = alice_frame.expect("Alice 应收到自身实体帧");
    assert!(has_alias(&alice_initial, "temperature_c"));
    assert!(has_alias(&alice_initial, "setpoint_c"));
    // Bob 在 AOI 可见范围内，但尚未进入服务端 scope：AOI 不得扩大授权。
    assert!(bob
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = bob_frame {
        assert!(!has_alias(&frame, "temperature_c"));
    }

    // 显式加入 scope 后，AOI 与 scope 交集生效：只得到订阅者字段。
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(stable, bob_conn));
    let mut bob_ready = false;
    for _ in 0..32 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        if let Some(frame) = bob.bridge.take_field_frame() {
            if has_alias(&frame, "temperature_c") {
                assert!(!has_alias(&frame, "setpoint_c"));
                bob_ready = true;
                break;
            }
        }
    }
    assert!(bob_ready, "AOI 可见且 scope 授权后 Bob 应收到公共字段");

    // 无固定步下移出 AOI 范围，订阅和 owner 都应立即清空。
    for app in [&mut server.app, &mut alice.app, &mut bob.app] {
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    }
    let tick = sim_state(server.app.world()).expect("API4 状态").tick();
    server
        .app
        .world_mut()
        .entity_mut(bob_observer)
        .insert(Transform::from_translation(Vec3::new(1000.0, 0.0, 0.0)));
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 状态").tick(),
        tick
    );
    assert!(bob
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = bob.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
    }

    // 移回 AOI 范围后，仍需 scope 仍在才恢复公共字段。
    server
        .app
        .world_mut()
        .entity_mut(bob_observer)
        .insert(Transform::from_translation(Vec3::ZERO));
    let mut bob_back = false;
    for _ in 0..32 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        if let Some(frame) = bob.bridge.take_field_frame() {
            if has_alias(&frame, "temperature_c") {
                bob_back = true;
                break;
            }
        }
    }
    assert!(bob_back, "回到 AOI 范围后 Bob 应重新获得授权字段");

    // AOI 模式下重复归属立即清空 Alice 的全部订阅与 owner。
    let duplicate_alice = server
        .app
        .world_mut()
        .spawn(NetworkPlayer { client: alice_conn })
        .id();
    pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 状态").tick(),
        tick
    );
    assert!(alice
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = alice.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
        assert!(!has_alias(&frame, "setpoint_c"));
    }
    server.app.world_mut().despawn(duplicate_alice);
    let mut alice_restored = None;
    for _ in 0..32 {
        pump_clients(&mut server.app, &mut [&mut alice.app, &mut bob.app]);
        if let Some(frame) = alice.bridge.take_field_frame() {
            if has_alias(&frame, "setpoint_c") {
                alice_restored = Some(frame);
                break;
            }
        }
    }
    let alice_restored = alice_restored.expect("移除重复归属后 Alice 应恢复");
    assert!(has_alias(&alice_restored, "temperature_c"));

    // 移除 Bob 的观察者本体：即使 AoIManager 仍残存旧缓存，也必须按缺
    // AoiObserver 拒绝（这里只跑 PostUpdate，避免 Update 中的 AOI 更新掩盖漏洞）。
    server
        .app
        .world_mut()
        .entity_mut(bob_observer)
        .remove::<AoiObserver>();
    assert!(server
        .app
        .world()
        .resource::<AoIManager>()
        .get_visible_targets(bob_observer)
        .is_some());
    server.app.world_mut().run_schedule(PostUpdate);
    server.app.exchange_with_client(&mut bob.app);
    bob.app.update();
    assert_eq!(
        sim_state(server.app.world()).expect("API4 状态").tick(),
        tick
    );
    assert!(bob
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = bob.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
    }
}

#[test]
fn aoi_fixed_step_observer_removal_and_disconnect_do_not_leak_same_frame() {
    let compiled = compiled_incubator();
    let mut server = aoi_server_fixture(compiled.clone());
    assert!(server
        .app
        .world()
        .contains_resource::<DeferProjectionUntilPostUpdate>());
    let stable = server.stable;
    server.app.world_mut().entity_mut(server.entity).insert((
        Transform::from_translation(Vec3::ZERO),
        GlobalTransform::from_translation(Vec3::ZERO),
        Size(None),
        AoiObserver::new(15.0),
    ));
    let mut alice = client_fixture(&compiled);
    let alice_conn = connect_authorized(&mut server.app, &mut alice.app);
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(NetworkPlayer { client: alice_conn });
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(stable, alice_conn));
    let initial = pump_until_alias(&mut server.app, &mut alice, "setpoint_c");
    assert!(has_alias(&initial, "temperature_c"));

    // 固定步仍运行时移除观察者：同一实体帧内不得先按旧 AOI 入队数据。
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .remove::<AoiObserver>();
    let tick_before = sim_state(server.app.world()).expect("API4 状态").tick();
    let frames_before = server
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .expect("连接状态")
        .frames_sent;
    server
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step() * 2));
    server.app.update();
    let tick_after = sim_state(server.app.world()).expect("API4 状态").tick();
    assert!(tick_after > tick_before, "本帧必须实际运行固定步");
    let frames_after = server
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_status(alice_conn)
        .expect("连接状态")
        .frames_sent;
    assert!(
        frames_after <= frames_before + 1,
        "固定步不得在 PostUpdate 撤权前先入队旧 AOI 数据帧"
    );
    server.app.exchange_with_client(&mut alice.app);
    alice.app.update();
    assert!(alice
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = alice.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
        assert!(!has_alias(&frame, "setpoint_c"));
    }

    // 恢复观察者后重新授权，再验证断开连接的同帧固定步清理。
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(AoiObserver::new(15.0));
    let restored = pump_until_alias(&mut server.app, &mut alice, "setpoint_c");
    assert!(has_alias(&restored, "temperature_c"));
    let tick_before_disconnect = sim_state(server.app.world()).expect("API4 状态").tick();
    server
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(fixed_step() * 2));
    server.app.disconnect_client(&mut alice.app);
    assert!(
        sim_state(server.app.world()).expect("API4 状态").tick() > tick_before_disconnect,
        "断开帧仍实际运行固定步"
    );
    let client_projection = alice.app.world().resource::<ProjectionClient>();
    assert!(client_projection.observer().is_none());
    assert!(client_projection.state().is_none());
    assert_eq!(
        server
            .app
            .world()
            .resource::<ProjectionAuthority>()
            .connection_count(),
        0
    );
    if let Some(frame) = alice.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
        assert!(!has_alias(&frame, "setpoint_c"));
    }
}

#[test]
fn fixed_step_lock_restores_negotiated_timestep_on_server_and_replica() {
    let compiled = compiled_incubator();
    let mut server = server_fixture_with(compiled.clone());
    let negotiated = server.app.world().resource::<Time<Fixed>>().timestep();
    server
        .app
        .world_mut()
        .resource_mut::<Time<Fixed>>()
        .set_timestep(Duration::from_millis(40));
    server.app.update();
    assert_eq!(
        server.app.world().resource::<Time<Fixed>>().timestep(),
        negotiated,
        "服务端运行中误改固定步必须恢复协商值"
    );

    let mut replica = client_fixture(&compiled);
    let negotiated = replica.app.world().resource::<Time<Fixed>>().timestep();
    replica
        .app
        .world_mut()
        .resource_mut::<Time<Fixed>>()
        .set_timestep(Duration::from_millis(40));
    replica.app.update();
    assert_eq!(
        replica.app.world().resource::<Time<Fixed>>().timestep(),
        negotiated,
        "副本运行中误改固定步必须恢复协商值"
    );
}

#[test]
fn aoi_filter_without_aoi_manager_clears_authorizations() {
    let compiled = compiled_incubator();
    let mut server = server_fixture_options(compiled.clone(), false, true);
    let stable = server.stable;
    let mut alice = client_fixture(&server.compiled);
    let alice_conn = connect_authorized(&mut server.app, &mut alice.app);
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(NetworkPlayer { client: alice_conn });
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(stable, alice_conn));
    for _ in 0..8 {
        pump_one(&mut server.app, &mut alice.app);
    }
    assert!(alice
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.entity(stable))
        .is_none());
    if let Some(frame) = alice.bridge.take_field_frame() {
        assert!(!has_alias(&frame, "temperature_c"));
    }
}

#[test]
fn lost_authority_revokes_all_subscriptions_before_publish_without_fixed_step() {
    let mut server = server_fixture();
    let stable = server.stable;
    let mut alice = client_fixture(&server.compiled);
    let alice_conn = connect_authorized(&mut server.app, &mut alice.app);
    server
        .app
        .world_mut()
        .entity_mut(server.entity)
        .insert(NetworkPlayer { client: alice_conn });
    assert!(server
        .app
        .world_mut()
        .resource_mut::<CompiledServerScope>()
        .allow(stable, alice_conn));
    let initial = pump_until_alias(&mut server.app, &mut alice, "setpoint_c");
    assert!(has_alias(&initial, "temperature_c"));

    // 无固定步下角色失权：发布前同步必须撤销全部订阅与 owner。
    server
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    alice
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    let tick = sim_state(server.app.world()).expect("API4 状态").tick();
    *server.app.world_mut().resource_mut::<SimulationRole>() = SimulationRole::ClientReplica;
    pump_one(&mut server.app, &mut alice.app);
    assert_eq!(
        sim_state(server.app.world()).expect("API4 状态").tick(),
        tick,
        "失权撤权不得依赖固定步"
    );
    let lost = alice.bridge.take_field_frame().expect("失权帧");
    assert!(lost.catalog.entries().is_empty());
    assert!(lost.batch.samples.is_empty());
    let state = alice
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .expect("客户端投影状态");
    assert!(state.entity(stable).is_none());

    // 角色恢复后重新从真实 range 派生授权。
    *server.app.world_mut().resource_mut::<SimulationRole>() = SimulationRole::ServerAuthority;
    pump_until_alias(&mut server.app, &mut alice, "setpoint_c");

    // 只读会话同样撤销全部订阅。
    server.app.world_mut().insert_resource(ReadOnlySession);
    pump_one(&mut server.app, &mut alice.app);
    let read_only = alice.bridge.take_field_frame().expect("只读失权帧");
    assert!(read_only.catalog.entries().is_empty());
    assert!(read_only.batch.samples.is_empty());
    let state = alice
        .app
        .world()
        .resource::<ProjectionClient>()
        .state()
        .expect("客户端投影状态");
    assert!(state.entity(stable).is_none());
}

#[test]
fn preset_roles_host_identity_and_protocol_identity_are_checked() {
    let compiled = compiled_incubator();
    let modified_rules = compiled_with(
        &LAB_RULES.replace("\"ticks\": 5", "\"ticks\": 6"),
        LAB_VIEWS,
    );
    let modified_views = compiled_with(LAB_RULES, &LAB_VIEWS.replace("0.001", "0.002"));

    // 与目标角色一致的预设角色应被接受。
    let mut app = replicon_app();
    let dynamic = DynamicWorld::bind_compiled(app.world_mut(), &compiled).expect("绑定编译定义");
    app.insert_resource(SimulationRole::ServerAuthority);
    app.insert_resource(CompiledSurvivalHost::new(
        compiled.clone(),
        Budget::default(),
    ));
    app.add_plugins(CompiledNetServerPlugin::new(compiled.clone(), dynamic));
    app.finish();

    let mut app = replicon_app();
    app.insert_resource(SimulationRole::ClientReplica);
    app.insert_resource(CompiledSurvivalHost::new(
        compiled.clone(),
        Budget::default(),
    ));
    app.add_plugins(CompiledNetReplicaPlugin::new(
        compiled.clone(),
        ClientBridge::new(1).field_frame_slot(),
    ));
    app.finish();

    // 反向角色必须拒绝。
    let mut app = replicon_app();
    let dynamic = DynamicWorld::bind_compiled(app.world_mut(), &compiled).expect("绑定编译定义");
    app.insert_resource(SimulationRole::ClientReplica);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetServerPlugin::new(
            compiled.clone(),
            dynamic.clone(),
        ));
    }));
    assert!(result.is_err(), "服务器不得复用 ClientReplica 角色");

    let mut app = replicon_app();
    app.insert_resource(SimulationRole::ServerAuthority);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled.clone(),
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(result.is_err(), "副本不得复用 ServerAuthority 角色");

    // CompiledSurvivalHost 与网络装配模拟身份不一致必须预检拒绝。
    let mut app = replicon_app();
    let dynamic = DynamicWorld::bind_compiled(app.world_mut(), &compiled).expect("绑定编译定义");
    app.insert_resource(CompiledSurvivalHost::new(
        modified_rules.clone(),
        Budget::default(),
    ));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetServerPlugin::new(
            compiled.clone(),
            dynamic.clone(),
        ));
    }));
    assert!(
        result.is_err(),
        "CompiledSurvivalHost 规则身份不一致必须拒绝"
    );
    let mut app = replicon_app();
    app.insert_resource(CompiledSurvivalHost::new(
        modified_rules.clone(),
        Budget::default(),
    ));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled.clone(),
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(
        result.is_err(),
        "副本 CompiledSurvivalHost 规则身份不一致必须拒绝"
    );

    // 缺少编译原生签名，在绑定定义时即拒绝。
    let survival = compile_survival_simulation().expect("可信生存模拟可编译");
    let mut app = replicon_app();
    assert!(matches!(
        DynamicWorld::bind(app.world_mut(), survival.definition()),
        Err(game_engine::dynamic::DynamicError::MissingNativeBinding { .. })
    ));

    // 规则/视图/固定步任一不一致都不能完成协议校验与授权绑定。
    for wrong in [modified_rules, modified_views] {
        let server = server_fixture_with(compiled.clone());
        let mut wrong_client = client_fixture(&wrong);
        assert_ne!(
            *server.app.world().resource::<ProtocolHash>(),
            *wrong_client.app.world().resource::<ProtocolHash>()
        );
        let mut server = server;
        server.app.connect_client(&mut wrong_client.app);
        let connection = **wrong_client.app.world().resource::<TestClientEntity>();
        assert!(
            server
                .app
                .world()
                .get::<AuthorizedClient>(connection)
                .is_none(),
            "规则或视图不同的客户端不得授权"
        );
        assert!(server
            .app
            .world()
            .resource::<ProjectionAuthority>()
            .observer_for(connection)
            .is_none());
        assert!(server
            .app
            .world()
            .resource::<Messages<DisconnectRequest>>()
            .iter_current_update_messages()
            .any(|request| request.client == connection));
    }

    let server = server_fixture_with(compiled.clone());
    let mut wrong_step = client_fixture_with_hz(&compiled, 30.0);
    assert_ne!(
        *server.app.world().resource::<ProtocolHash>(),
        *wrong_step.app.world().resource::<ProtocolHash>()
    );
    let mut server = server;
    server.app.connect_client(&mut wrong_step.app);
    let connection = **wrong_step.app.world().resource::<TestClientEntity>();
    assert!(
        server
            .app
            .world()
            .get::<AuthorizedClient>(connection)
            .is_none(),
        "固定步不同的客户端不得授权"
    );
}

#[test]
fn legacy_rule_runtime_is_rejected_by_compiled_endpoints() {
    let compiled = compiled_incubator();

    let mut app = replicon_app();
    app.insert_resource(RuleTick(0));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled.clone(),
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(result.is_err(), "旧规则执行器资源必须被拒绝");

    let mut app = replicon_app();
    app.insert_resource(PreparedRules::builtin(true).unwrap());
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled.clone(),
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(result.is_err(), "旧 PreparedRules 资源必须被拒绝");

    let mut app = replicon_app();
    app.insert_resource(SimulationState::default());
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled,
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(result.is_err(), "副本不得接受已安装的规则运行时");
}

#[test]
fn replica_rejects_preexisting_authority_state() {
    let compiled = compiled_incubator();
    let mut app = replicon_app();
    app.world_mut().spawn(ExactHealth::full(5));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        app.add_plugins(CompiledNetReplicaPlugin::new(
            compiled,
            ClientBridge::new(1).field_frame_slot(),
        ));
    }));
    assert!(result.is_err(), "副本必须拒绝预装权威模拟状态的候选 App");
}

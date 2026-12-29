//! 远端投影表现接入的独立集成用例。
//!
//! 使用真实 `MinimalPlugins + RepliconPlugins + ProjectionClient/ServerPlugin`
//! 回环验证：同渲染帧多 tick 推进与插值、重复 tick 仅刷新授权、目录变化无样本
//! 立即清历史、断线清理与旧会话禁止重入，以及服务器时间插值延迟与上界。

#![cfg(feature = "net")]

use std::time::Duration;

use bevy::{prelude::*, state::app::StatesPlugin, time::TimeUpdateStrategy};
use bevy_replicon::{
    prelude::*,
    test_app::{ServerTestAppExt, TestClientEntity},
};
use game_core::presentation::field_bridge::FieldBatch;
use game_core::presentation::remote_projection::{
    RemoteProjection, RemoteProjectionError, RemoteProjectionPlugin,
    DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS, MAX_SERVER_INTERPOLATION_DELAY_TICKS,
};
use game_core::presentation::{
    FieldCatalog, FieldId, FieldSampleConfig, FieldShortId, PublicFieldCatalog, SampleResolution,
};
use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldValue, HostAuthorization, RuleCapabilities,
    StableTypeId,
};
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::StableEntityId;
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::net::{
    ProjectionAuthority, ProjectionClient, ProjectionClientPlugin, ProjectionDownstream,
    ProjectionSample, ProjectionServerPlugin,
};
use game_engine::projection::{CatalogVersion, ObserverId, Projection, SessionId, MAX_WIRE_BYTES};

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

fn base_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins.set(ServerPlugin::new(PostUpdate)),
    ));
    app.insert_resource(Time::<Fixed>::from_duration(FIXED_STEP));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(FIXED_STEP));
    app
}

fn client_app() -> App {
    let mut app = base_app();
    app.add_plugins((
        ProjectionClientPlugin::default(),
        RemoteProjectionPlugin::new(),
    ));
    app.finish();
    app.cleanup();
    app
}

struct ServerFixture {
    app: App,
    dynamic: DynamicWorld,
    entity: Entity,
    stable: StableEntityId,
}

fn server_app() -> ServerFixture {
    let compiled = compiled_incubator();
    let mut app = base_app();
    let dynamic = DynamicWorld::bind(app.world_mut(), compiled.definition()).expect("绑定动态定义");
    let (entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("生成无空间温控实体");
    app.add_plugins(ProjectionServerPlugin::new(compiled, dynamic.clone()));
    app.finish();
    app.cleanup();
    ServerFixture {
        app,
        dynamic,
        entity,
        stable,
    }
}

fn pump(server: &mut App, client: &mut App) {
    server.update();
    server.exchange_with_client(client);
    client.update();
}

fn connect_authorized(server: &mut App, client: &mut App) -> Entity {
    server.connect_client(client);
    let connection = **client.world().resource::<TestClientEntity>();
    for _ in 0..16 {
        if server.world().get::<AuthorizedClient>(connection).is_some()
            && server
                .world()
                .resource::<ProjectionAuthority>()
                .observer_for(connection)
                .is_some()
        {
            return connection;
        }
        pump(server, client);
    }
    panic!("连接未在协议校验后绑定到投影观察者");
}

fn connected_host() -> (ServerFixture, App, Entity) {
    let mut host = server_app();
    let stable = host.stable;
    let mut client = client_app();
    let connection = connect_authorized(&mut host.app, &mut client);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(connection, stable));
        assert!(authority.set_owner(stable, Some(connection)));
    }
    for _ in 0..24 {
        pump(&mut host.app, &mut client);
        if remote(&client).last_sampled_tick().is_some() && remote(&client).catalog().len() == 2 {
            break;
        }
    }
    assert!(
        remote(&client).last_sampled_tick().is_some(),
        "应收到至少一条含 tick 的投影样本"
    );
    assert_eq!(remote(&client).catalog().len(), 2);
    (host, client, connection)
}

fn remote(app: &App) -> &RemoteProjection {
    app.world().resource::<RemoteProjection>()
}

fn sample(app: &mut App, render_tick: f64) -> Result<FieldBatch, RemoteProjectionError> {
    app.world_mut()
        .resource_mut::<RemoteProjection>()
        .sample_at(render_tick)
}

fn sample_at_server_time(
    app: &mut App,
    server_time_tick: f64,
) -> Result<FieldBatch, RemoteProjectionError> {
    app.world_mut()
        .resource_mut::<RemoteProjection>()
        .sample_at_server_time(server_time_tick)
}

fn revoked_owner_handshake(
    observer: ObserverId,
    session: SessionId,
    stable: StableEntityId,
) -> (Vec<u8>, CatalogVersion) {
    let compiled = compiled_incubator();
    let mut world = World::new();
    let dynamic = DynamicWorld::bind(&mut world, compiled.definition()).expect("绑定握手夹具");
    let mut projection =
        Projection::from_compiled(&mut world, &compiled, &dynamic).expect("构造握手投影器");
    let test_session = projection.connect(observer).expect("建立同会话");
    assert_eq!(test_session, session, "夹具会话必须与客户端一致");
    assert!(projection.subscribe(observer, stable));
    projection
        .refresh_public_catalog(observer)
        .expect("推进目录版本 1");
    assert!(projection.set_owner(stable, Some(observer)));
    projection
        .refresh_public_catalog(observer)
        .expect("推进目录版本 2");
    assert!(projection.set_owner(stable, None));
    projection
        .refresh_public_catalog(observer)
        .expect("推进目录版本 3");
    let handshake = projection
        .encode_handshake(observer, MAX_WIRE_BYTES)
        .expect("编码撤权目录握手");
    let version = projection
        .refresh_public_catalog(observer)
        .expect("读取最终目录版本")
        .version;
    (handshake, version)
}

fn write_temperature(host: &mut ServerFixture, value: i32) {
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

fn alias_short_id(catalog: &FieldCatalog, alias: &str) -> FieldShortId {
    catalog
        .entries()
        .iter()
        .find(|entry| entry.alias == alias)
        .map(|entry| entry.short_id)
        .unwrap_or_else(|| panic!("目录中缺少 {alias}"))
}

fn sample_value(batch: &FieldBatch, entity: StableEntityId, field: FieldShortId) -> Option<f32> {
    batch
        .samples
        .iter()
        .find(|sample| sample.entity == entity && sample.field == field)
        .map(|sample| sample.value)
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "值 {actual} 应接近 {expected}"
    );
}

#[test]
fn remote_projection_accepts_resource_limits_without_connection() {
    let mut projection = RemoteProjection::new(FieldSampleConfig::default(), u64::MAX, FIXED_STEP)
        .expect("默认采样配置与非零固定步应可构造");
    assert_eq!(
        projection.interpolation_delay_ticks(),
        MAX_SERVER_INTERPOLATION_DELAY_TICKS
    );
    assert_eq!(
        projection.max_interpolation_delay_ticks(),
        MAX_SERVER_INTERPOLATION_DELAY_TICKS
    );
    assert_eq!(projection.interpolation_upper_bound_tick(), None);
    assert_eq!(projection.catalog().len(), 0);
    assert!(projection.sample_at_server_time(1.0).is_err());
    assert!(RemoteProjection::new(FieldSampleConfig::default(), 0, Duration::ZERO).is_err());
    let default = RemoteProjection::new(
        FieldSampleConfig::default(),
        DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS,
        FIXED_STEP,
    )
    .expect("默认延迟应有效");
    assert_eq!(default.server_time_tick(123), None);
}

#[test]
fn same_frame_samples_advance_history_by_server_tick_and_interpolate() {
    let (mut host, mut client, _connection) = connected_host();
    let stable = host.stable;
    let temp_id = alias_short_id(remote(&client).catalog(), "temperature_c");
    let before_tick = remote(&client).last_sampled_tick().unwrap();

    // 两次服务器固定步都只在最后一次交换后到达同一个客户端渲染帧。
    write_temperature(&mut host, 20_250);
    host.app.update();
    write_temperature(&mut host, 20_450);
    host.app.update();
    host.app.exchange_with_client(&mut client);
    client.update();

    let after_tick = remote(&client)
        .last_sampled_tick()
        .expect("同帧样本应推进 tick");
    assert_eq!(
        after_tick,
        before_tick + 2,
        "同一渲染帧内的两条样本必须按服务器 tick 逐条推进"
    );
    assert_eq!(
        remote(&client).interpolation_upper_bound_tick(),
        Some(after_tick)
    );

    let mid_render = before_tick as f64 + 1.5;
    let mid = sample(&mut client, mid_render).expect("中间时刻应可批量采样");
    let mid_temperature = mid
        .samples
        .iter()
        .find(|sample| sample.entity == stable && sample.field == temp_id)
        .expect("温度字段应插值");
    close(mid_temperature.value, 20.35);
    assert_eq!(mid_temperature.resolution, SampleResolution::Interpolated);

    let latest = sample(&mut client, after_tick as f64).expect("最新 tick 应可批量采样");
    close(
        sample_value(&latest, stable, temp_id).expect("最新温度"),
        20.45,
    );
}

#[test]
fn duplicate_tick_refreshes_authorization_without_rewriting_history() {
    let (mut host, mut client, connection) = connected_host();
    let stable = host.stable;
    let temp_id = alias_short_id(remote(&client).catalog(), "temperature_c");

    write_temperature(&mut host, 20_250);
    pump(&mut host.app, &mut client);
    let tick = remote(&client).last_sampled_tick().unwrap();
    let exact_before = sample(&mut client, tick as f64).expect("已记录 tick 应可采样");
    close(sample_value(&exact_before, stable, temp_id).unwrap(), 20.25);

    // 无固定步的同 tick 重同步会带来新数值，但重复 tick 只刷新授权。
    write_temperature(&mut host, 20_999);
    host.app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    assert!(host
        .app
        .world_mut()
        .resource_mut::<ProjectionAuthority>()
        .request_resync(connection));
    host.app.update();
    host.app.exchange_with_client(&mut client);
    client.update();

    assert_eq!(
        remote(&client).last_sampled_tick(),
        Some(tick),
        "重复 tick 不得推进采样时间"
    );
    let duplicate = sample(&mut client, tick as f64).expect("重复 tick 刷新授权后仍可采样");
    close(
        sample_value(&duplicate, stable, temp_id).expect("保留同 tick 旧历史值"),
        20.25,
    );

    // 下一个新 tick 才记录新数值。
    host.app
        .insert_resource(TimeUpdateStrategy::ManualDuration(FIXED_STEP));
    pump(&mut host.app, &mut client);
    assert_eq!(remote(&client).last_sampled_tick(), Some(tick + 1));
    let next = sample(&mut client, (tick + 1) as f64).expect("新 tick 应记录新样本");
    close(
        sample_value(&next, stable, temp_id).expect("新 tick 温度"),
        20.999,
    );
}

#[test]
fn catalog_change_without_sample_clears_history_immediately() {
    let (host, mut client, _connection) = connected_host();
    let stable = host.stable;
    let temp_id = alias_short_id(remote(&client).catalog(), "temperature_c");
    let tick = remote(&client).last_sampled_tick().unwrap();
    let before_change = sample(&mut client, tick as f64).expect("撤权前应有历史值");
    assert!(sample_value(&before_change, stable, temp_id).is_some());

    let observer = client
        .world()
        .resource::<ProjectionClient>()
        .observer()
        .expect("客户端已绑定观察者");
    let session = client
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.session())
        .expect("客户端已握手");
    let (handshake, expected_version) = revoked_owner_handshake(observer, session, stable);

    client
        .world_mut()
        .write_message(ProjectionDownstream::Bytes {
            tick: 0,
            bytes: handshake,
        });
    client.update();

    assert_eq!(
        remote(&client).public_catalog_version(),
        Some(expected_version),
        "无样本目录变化也必须立即生效"
    );
    assert_eq!(remote(&client).catalog().len(), 1);
    assert!(remote(&client)
        .catalog()
        .entries()
        .iter()
        .all(|entry| entry.alias == "temperature_c"));
    let cleared = sample(&mut client, tick as f64).expect("目录变化后采样应返回清空结果");
    assert!(cleared.samples.is_empty(), "目录变化无样本也必须立即清历史");
    assert!(cleared.expired.is_empty());
}

#[test]
fn first_connection_same_frame_old_sample_then_revocation_without_new_sample() {
    let (host, mut client, _connection) = connected_host();
    let stable = host.stable;
    let old_state = client
        .world()
        .resource::<ProjectionClient>()
        .state()
        .expect("旧状态存在")
        .clone();
    let old_catalog: PublicFieldCatalog = client
        .world()
        .resource::<ProjectionClient>()
        .catalog()
        .expect("旧目录存在")
        .clone();
    let old_tick = remote(&client).last_sampled_tick().unwrap();
    let observer = client
        .world()
        .resource::<ProjectionClient>()
        .observer()
        .expect("客户端已绑定观察者");
    let session = client
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.session())
        .expect("客户端已握手");
    let (handshake, expected_version) = revoked_owner_handshake(observer, session, stable);

    // 模拟远端投影首次接入同一渲染帧：先收到旧授权样本，随后拿到撤权目录
    // 握手且没有更新的样本；最终状态必须以客户端最终目录/状态收紧。
    client.world_mut().insert_resource(
        RemoteProjection::new(
            FieldSampleConfig::default(),
            DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS,
            FIXED_STEP,
        )
        .expect("重建首次连接资源"),
    );
    client.world_mut().write_message(ProjectionSample {
        tick: old_tick + 1,
        state: old_state,
        catalog: old_catalog,
    });
    client
        .world_mut()
        .write_message(ProjectionDownstream::Bytes {
            tick: old_tick + 1,
            bytes: handshake,
        });
    client.update();

    let projection = remote(&client);
    assert!(projection.last_error().is_none());
    assert_eq!(projection.public_catalog_version(), Some(expected_version));
    assert_eq!(
        projection.catalog().len(),
        1,
        "旧授权样本不得把已撤销字段写回最终目录"
    );
    assert!(projection
        .catalog()
        .entries()
        .iter()
        .all(|entry| entry.alias == "temperature_c"));
    let cleared = sample(&mut client, (old_tick + 1) as f64).expect("收紧后采样");
    assert!(
        cleared.samples.is_empty(),
        "撤权目录无更新样本时历史必须保持清空"
    );
}

#[test]
fn disconnect_clears_history_and_old_session_cannot_reenter() {
    let (mut host, mut client, _connection) = connected_host();
    let stable = host.stable;
    let old_state = client
        .world()
        .resource::<ProjectionClient>()
        .state()
        .expect("旧状态存在")
        .clone();
    let old_catalog: PublicFieldCatalog = client
        .world()
        .resource::<ProjectionClient>()
        .catalog()
        .expect("旧目录存在")
        .clone();
    let old_tick = remote(&client).last_sampled_tick().unwrap();
    let old_session = old_state.session().expect("旧会话");

    host.app.disconnect_client(&mut client);
    assert!(host
        .app
        .world()
        .resource::<ProjectionAuthority>()
        .connection_count()
        .eq(&0));
    assert!(remote(&client).catalog().is_empty());
    assert_eq!(remote(&client).last_sampled_tick(), None);
    let disconnected = sample(&mut client, old_tick as f64);
    assert_eq!(disconnected, Err(RemoteProjectionError::NotConnected));

    // 断线期间注入旧会话样本也不得重入。
    client.world_mut().write_message(ProjectionSample {
        tick: old_tick + 100,
        state: old_state.clone(),
        catalog: old_catalog.clone(),
    });
    client.update();
    assert!(remote(&client).catalog().is_empty());
    assert_eq!(remote(&client).last_sampled_tick(), None);

    // 重连得到新会话并重新授权。
    let new_connection = connect_authorized(&mut host.app, &mut client);
    {
        let mut authority = host.app.world_mut().resource_mut::<ProjectionAuthority>();
        assert!(authority.subscribe_client(new_connection, stable));
        assert!(authority.set_owner(stable, Some(new_connection)));
    }
    for _ in 0..24 {
        pump(&mut host.app, &mut client);
        if remote(&client).last_sampled_tick().is_some() && remote(&client).catalog().len() == 2 {
            break;
        }
    }
    let new_session = client
        .world()
        .resource::<ProjectionClient>()
        .state()
        .and_then(|state| state.session())
        .expect("重连已握手");
    assert_ne!(new_session, old_session);
    let new_tick = remote(&client).last_sampled_tick().unwrap();
    assert_ne!(new_tick, old_tick + 100);

    // 新会话期间旧会话样本被丢弃，不改变当前 tick/目录/历史。
    client.world_mut().write_message(ProjectionSample {
        tick: old_tick + 500,
        state: old_state,
        catalog: old_catalog,
    });
    client.update();
    assert_eq!(remote(&client).last_sampled_tick(), Some(new_tick));
    assert_eq!(remote(&client).catalog().len(), 2);
    assert!(remote(&client).last_error().is_none());
}

#[test]
fn server_time_interpolation_applies_delay_and_upper_bound() {
    let (mut host, mut client, _connection) = connected_host();
    let stable = host.stable;
    let temp_id = alias_short_id(remote(&client).catalog(), "temperature_c");
    let before_tick = remote(&client).last_sampled_tick().unwrap();

    write_temperature(&mut host, 20_250);
    host.app.update();
    write_temperature(&mut host, 20_450);
    host.app.update();
    host.app.exchange_with_client(&mut client);
    client.update();
    let latest_tick = remote(&client).last_sampled_tick().unwrap();
    assert_eq!(latest_tick, before_tick + 2);
    assert_eq!(
        remote(&client).interpolation_delay_ticks(),
        DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS
    );
    assert_eq!(
        remote(&client).max_interpolation_delay_ticks(),
        MAX_SERVER_INTERPOLATION_DELAY_TICKS
    );

    // server_time = latest + 1, delay = 2 => render = latest - 1 (前一 tick 精确值)。
    let previous =
        sample_at_server_time(&mut client, latest_tick as f64 + 1.0).expect("服务器时间延迟采样");
    close(
        sample_value(&previous, stable, temp_id).expect("延迟采样温度"),
        20.25,
    );
    assert_eq!(
        sample_value(&previous, stable, temp_id)
            .map(|_| previous.render_tick)
            .unwrap(),
        (latest_tick - 1) as f64
    );

    // 服务器时间远超最新样本时，渲染时刻被上界夹到最新样本，绝不外推。
    let clamped =
        sample_at_server_time(&mut client, latest_tick as f64 + 100.0).expect("超上界采样");
    assert_eq!(clamped.render_tick, latest_tick as f64);
    close(
        sample_value(&clamped, stable, temp_id).expect("上界采样温度"),
        20.45,
    );
    let at_upper = sample(&mut client, latest_tick as f64).expect("最新 tick 采样");
    close(
        sample_value(&at_upper, stable, temp_id).expect("最新 tick 温度"),
        20.45,
    );
}

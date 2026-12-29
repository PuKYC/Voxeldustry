//! 通用批量字段桥的真实温控投影用例：
//! 授权目录过滤、撤权即清、断线/重连重置与目录错误失败关闭。

use bevy::ecs::entity::Entity;
use bevy::ecs::world::World;

use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization, RuleCapabilities,
    StableTypeId,
};
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::StableEntityId;
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::projection::{ObserverId, Projection, SessionId};

use crate::presentation::field_bridge::{FieldBatch, FieldBatchBridge, FieldBridgeError};
use crate::presentation::{
    FieldCatalog, FieldCatalogError, FieldSampleError, FieldShortId, PublicFieldCatalog,
    SampleResolution,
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

fn compiled_incubator() -> CompiledSimulation {
    let preflight = preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("§5.1 清单预检必须成功");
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

struct Host {
    world: World,
    dynamic: DynamicWorld,
    compiled: CompiledSimulation,
    entity: Entity,
    stable: StableEntityId,
}

impl Host {
    fn new() -> Self {
        let compiled = compiled_incubator();
        let mut world = World::new();
        let dynamic = DynamicWorld::bind(&mut world, compiled.definition()).expect("绑定动态定义");
        let (entity, stable) = dynamic
            .spawn_from_prototype(&mut world, "lab:incubator")
            .expect("生成无空间温控实体");
        Self {
            world,
            dynamic,
            compiled,
            entity,
            stable,
        }
    }

    fn projection(&mut self) -> Projection {
        Projection::from_compiled(&mut self.world, &self.compiled, &self.dynamic)
            .expect("温控投影必须校验通过")
    }

    fn write_field(&mut self, field: u32, value: i32) {
        self.dynamic
            .write_field(
                &mut self.world,
                self.entity,
                THERMAL,
                FieldId::new(field),
                FieldValue::I32(value),
            )
            .expect("写入温度字段");
    }

    fn write_temperature(&mut self, value: i32) {
        self.write_field(1, value);
    }

    fn write_setpoint(&mut self, value: i32) {
        self.write_field(2, value);
    }
}

fn attach_owner(
    host: &mut Host,
    projection: &mut Projection,
    raw_observer: u64,
) -> (ObserverId, SessionId, PublicFieldCatalog) {
    let observer = ObserverId::new(raw_observer);
    let session = projection.connect(observer).expect("建立观察者会话");
    assert!(projection.subscribe(observer, host.stable));
    assert!(projection.set_owner(host.stable, Some(observer)));
    let catalog = projection
        .refresh_public_catalog(observer)
        .expect("刷新授权公共目录");
    (observer, session, catalog)
}

fn connect_bridge(
    observer: ObserverId,
    session: SessionId,
    catalog: &PublicFieldCatalog,
) -> FieldBatchBridge {
    let mut bridge = FieldBatchBridge::new(observer, catalog).expect("构造字段桥");
    bridge.establish_session(session);
    assert_eq!(bridge.public_catalog_version(), Some(catalog.version));
    bridge
}

fn apply_refresh(
    bridge: &mut FieldBatchBridge,
    projection: &mut Projection,
    host: &Host,
    observer: ObserverId,
) {
    let frame = projection
        .refresh_observer(&host.world, observer)
        .expect("刷新投影帧");
    bridge.apply_frame(&frame).expect("应用投影帧");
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
fn real_temperature_bridge_filters_private_aliases_and_revokes_without_fixed_step() {
    let mut host = Host::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let (alice, alice_session, alice_public) = attach_owner(&mut host, &mut projection, 1);

    // 所有者目录只包含公共目录授权的两个别名。
    let mut alice_bridge = connect_bridge(alice, alice_session, &alice_public);
    assert_eq!(alice_bridge.catalog().len(), 2);
    assert!(alice_bridge
        .catalog()
        .entries()
        .iter()
        .any(|entry| entry.alias == "setpoint_c"));
    let temperature_id = alias_short_id(alice_bridge.catalog(), "temperature_c");
    let setpoint_id = alias_short_id(alice_bridge.catalog(), "setpoint_c");
    apply_refresh(&mut alice_bridge, &mut projection, &host, alice);
    alice_bridge.sample_tick(0).unwrap();

    host.write_temperature(20_250);
    host.write_setpoint(21_000);
    apply_refresh(&mut alice_bridge, &mut projection, &host, alice);
    alice_bridge.sample_tick(1).unwrap();
    let before_render = alice_bridge.state().clone();
    let mid = alice_bridge.sample_at(0.5).unwrap();
    assert_eq!(alice_bridge.state(), &before_render, "采样不得反写投影状态");
    let temp_mid = mid
        .samples
        .iter()
        .find(|sample| sample.entity == entity && sample.field == temperature_id)
        .expect("温度样本");
    close(temp_mid.value, 20.125);
    assert_eq!(temp_mid.resolution, SampleResolution::Interpolated);
    let setpoint_mid = mid
        .samples
        .iter()
        .find(|sample| sample.entity == entity && sample.field == setpoint_id)
        .expect("目标温度样本");
    close(setpoint_mid.value, 20.5);
    assert_eq!(setpoint_mid.resolution, SampleResolution::Stepped);

    // 无权观察者：公共目录只有 subscribers 字段，短目录绝不能含私有别名 setpoint_c。
    let bob = ObserverId::new(2);
    let bob_session = projection.connect(bob).expect("建立订阅者会话");
    assert!(projection.subscribe(bob, entity));
    let bob_public = projection
        .refresh_public_catalog(bob)
        .expect("刷新订阅者目录");
    assert_eq!(bob_public.fields.len(), 1);
    assert!(bob_public.fields.iter().all(|field| field
        .presentation
        .as_ref()
        .is_none_or(|presentation| presentation.alias != "setpoint_c")));
    let bob_catalog = FieldCatalog::from_public_catalog(&bob_public).unwrap();
    assert_eq!(bob_catalog.len(), 1);
    assert_eq!(bob_catalog.entries()[0].alias, "temperature_c");
    assert!(bob_catalog
        .entries()
        .iter()
        .all(|entry| entry.alias != "setpoint_c"));
    let mut bob_bridge = connect_bridge(bob, bob_session, &bob_public);
    let bob_temperature_id = alias_short_id(bob_bridge.catalog(), "temperature_c");
    apply_refresh(&mut bob_bridge, &mut projection, &host, bob);
    bob_bridge.sample_tick(1).unwrap();
    let bob_batch = bob_bridge.sample_at(1.0).unwrap();
    assert_eq!(bob_batch.samples.len(), 1);
    assert_eq!(bob_batch.samples[0].field, bob_temperature_id);
    assert!(bob_batch
        .samples
        .iter()
        .all(|sample| sample.field != setpoint_id));

    // 所有权转移：撤权并递增代次，目录刷新为新版本；没有新固定步也必须立即清历史。
    assert!(projection.set_owner(entity, Some(bob)));
    let revoked_public = projection
        .refresh_public_catalog(alice)
        .expect("刷新撤权后的目录");
    assert!(revoked_public.version > alice_public.version);
    assert_eq!(revoked_public.fields.len(), 1);
    let revoke_frame = projection
        .refresh_observer(&host.world, alice)
        .expect("刷新撤权帧");
    assert!(alice_bridge.apply_public_catalog(&revoked_public).unwrap());
    alice_bridge.apply_frame(&revoke_frame).unwrap();
    assert_eq!(alice_bridge.catalog().len(), 1);
    assert!(alice_bridge
        .catalog()
        .entries()
        .iter()
        .all(|entry| entry.alias != "setpoint_c"));
    assert_eq!(alice_bridge.tracked_entity_count(), 0);
    assert_eq!(alice_bridge.history_len(entity, temperature_id), 0);
    assert_eq!(alice_bridge.history_len(entity, setpoint_id), 0);

    let immediate = alice_bridge.sample_at(1.0).unwrap();
    assert!(
        immediate.samples.is_empty(),
        "撤权后的旧历史不得继续插值或显示"
    );
    assert_eq!(
        immediate.public_catalog_version,
        Some(revoked_public.version)
    );

    // 后续固定步仅记录当前仍授权的温度字段。
    alice_bridge.sample_tick(2).unwrap();
    let after = alice_bridge.sample_at(2.0).unwrap();
    let current = alias_short_id(alice_bridge.catalog(), "temperature_c");
    close(sample_value(&after, entity, current).unwrap(), 20.25);
    assert!(after
        .samples
        .iter()
        .all(|sample| sample.field != setpoint_id));
}

#[test]
fn real_temperature_bridge_disconnect_and_reconnect_reset_session_history_and_catalog() {
    let mut host = Host::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let (observer, session, catalog) = attach_owner(&mut host, &mut projection, 10);
    let mut bridge = connect_bridge(observer, session, &catalog);
    let temperature_id = alias_short_id(bridge.catalog(), "temperature_c");
    let setpoint_id = alias_short_id(bridge.catalog(), "setpoint_c");
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(0).unwrap();
    host.write_temperature(20_500);
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(1).unwrap();
    assert_eq!(bridge.history_len(entity, temperature_id), 2);
    assert_eq!(bridge.history_len(entity, setpoint_id), 2);

    projection.disconnect(observer);
    bridge.disconnect();
    assert_eq!(bridge.state().session(), None);
    assert_eq!(bridge.tracked_entity_count(), 0);
    assert_eq!(bridge.history_len(entity, temperature_id), 0);
    assert_eq!(bridge.catalog().len(), 0);
    assert_eq!(bridge.public_catalog_version(), None);
    let disconnected = bridge.sample_at(1.5).unwrap();
    assert_eq!(disconnected.session, None);
    assert_eq!(disconnected.public_catalog_version, None);
    assert!(disconnected.samples.is_empty());
    assert!(disconnected.expired.is_empty());

    // 重连是新会话且不继承所有权；新目录只有 subscribers 字段，旧历史不参与插值。
    let new_session = projection.connect(observer).expect("重连建立新会话");
    assert_ne!(new_session, session);
    assert!(projection.subscribe(observer, entity));
    let new_catalog = projection
        .refresh_public_catalog(observer)
        .expect("重连刷新目录");
    bridge.establish_session(new_session);
    assert!(bridge.apply_public_catalog(&new_catalog).unwrap());
    assert_eq!(bridge.catalog().len(), 1);
    assert!(bridge
        .catalog()
        .entries()
        .iter()
        .all(|entry| entry.alias == "temperature_c"));
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(0).unwrap();
    let reconnected = bridge.sample_at(0.0).unwrap();
    let current = alias_short_id(bridge.catalog(), "temperature_c");
    close(sample_value(&reconnected, entity, current).unwrap(), 20.5);
    assert!(reconnected
        .samples
        .iter()
        .all(|sample| sample.field != setpoint_id));
    assert_eq!(reconnected.session, Some(new_session));
}

#[test]
fn real_temperature_bridge_catalog_error_and_unauthorized_state_fail_closed() {
    let mut host = Host::new();
    let entity = host.stable;
    let mut projection = host.projection();
    let (observer, session, catalog) = attach_owner(&mut host, &mut projection, 20);
    let mut bridge = connect_bridge(observer, session, &catalog);
    let temperature_id = alias_short_id(bridge.catalog(), "temperature_c");
    let setpoint_id = alias_short_id(bridge.catalog(), "setpoint_c");
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(0).unwrap();
    host.write_temperature(20_250);
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(1).unwrap();

    // 类别 1：公共目录本身损坏（空别名）-> 失败关闭并清掉历史与短目录。
    let mut malformed = catalog.clone();
    let malformed_entry = malformed
        .fields
        .iter_mut()
        .find(|field| {
            field
                .presentation
                .as_ref()
                .is_some_and(|presentation| presentation.alias == "setpoint_c")
        })
        .expect("公共目录含目标温度");
    if let Some(presentation) = malformed_entry.presentation.as_mut() {
        presentation.alias.clear();
    }
    let error = bridge.apply_public_catalog(&malformed).unwrap_err();
    assert!(matches!(
        error,
        FieldBridgeError::Catalog(FieldCatalogError::InvalidPublicField { .. })
    ));
    assert_eq!(bridge.catalog().len(), 0);
    assert_eq!(bridge.public_catalog_version(), None);
    assert_eq!(bridge.tracked_entity_count(), 0);
    assert_eq!(bridge.history_len(entity, temperature_id), 0);
    assert_eq!(bridge.history_len(entity, setpoint_id), 0);
    // 状态里仍有展示字段但当前没有授权目录：采样必须拒绝并保持历史为空。
    let failed_sample = bridge.sample_at(1.0).unwrap_err();
    assert!(matches!(
        failed_sample,
        FieldBridgeError::Sample(FieldSampleError::UnknownField { .. })
    ));
    assert_eq!(bridge.tracked_entity_count(), 0);

    // 恢复有效目录后只接受公共目录中的字段。
    assert!(bridge.apply_public_catalog(&catalog).unwrap());
    apply_refresh(&mut bridge, &mut projection, &host, observer);
    bridge.sample_tick(2).unwrap();

    // 类别 2：目录被裁剪但状态仍带出目录外字段（模拟不匹配/越权投影）-> 采集异常清历史。
    let mut pruned = catalog.clone();
    pruned.fields.retain(|field| {
        !field
            .presentation
            .as_ref()
            .is_some_and(|presentation| presentation.alias == "setpoint_c")
    });
    assert!(bridge.apply_public_catalog(&pruned).unwrap());
    assert_eq!(bridge.catalog().len(), 1);
    assert_eq!(bridge.tracked_entity_count(), 0);
    let error = bridge.sample_at(2.0).unwrap_err();
    match error {
        FieldBridgeError::Sample(FieldSampleError::UnknownField { alias, .. }) => {
            assert_eq!(alias, "setpoint_c");
        }
        other => panic!("期望目录外字段被拒绝，实际 {other:?}"),
    }
    assert_eq!(bridge.tracked_entity_count(), 0);
    assert_eq!(bridge.history_len(entity, temperature_id), 0);
    assert_eq!(bridge.history_len(entity, setpoint_id), 0);
}

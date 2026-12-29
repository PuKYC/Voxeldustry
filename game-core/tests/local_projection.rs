//! 单机直通表现投影的真实温控集成用例。
//!
//! 覆盖显式插件装配、FixedPostUpdate 按权威 tick 采样且不重复历史、
//! PostUpdate 无固定步时的撤权/所有权变化/实体离开/断线清理、空目录与无匹配
//! 实体、错误失败关闭与恢复，以及客户端副本拒绝权威直通。

use bevy::prelude::*;
use bevy::time::{Fixed, TimeUpdateStrategy};

use game_core::presentation::field_bridge::FieldBatch;
use game_core::presentation::local_projection::{
    LocalProjection, LocalProjectionError, LocalProjectionPlugin,
};
use game_core::presentation::{FieldCatalog, FieldShortId, ObserverId, SampleResolution};
use game_core::rules::SimulationRole;

use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization, RuleCapabilities,
    StableTypeId,
};
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::StableEntityId;
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::projection::ProjectionError;
use game_engine::simulation::{
    self, state as sim_state, Budget, RuntimeFault, RuntimeSet, RuntimeStage, SimulationState,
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

struct Fixture {
    app: App,
    dynamic: DynamicWorld,
    entity: Entity,
    stable: StableEntityId,
    observer: ObserverId,
}

fn fixture() -> Fixture {
    fixture_with_setup(Budget::default(), |_| {})
}

fn fixture_with_budget(budget: Budget) -> Fixture {
    fixture_with_setup(budget, |_| {})
}

fn fixture_with_setup(budget: Budget, setup: impl FnOnce(&mut App)) -> Fixture {
    let compiled = compiled_incubator();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(TimeUpdateStrategy::FixedTimesteps(1));
    let dynamic =
        simulation::install(&mut app, compiled.clone(), budget).expect("安装真实无空间温控运行时");
    let (entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("生成无空间温控实体");
    let observer = ObserverId::new(1);
    app.add_plugins(LocalProjectionPlugin::new(
        compiled,
        dynamic.clone(),
        observer,
    ));
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.subscribe(stable));
        assert!(local.set_owner(stable, Some(observer)));
    }
    setup(&mut app);
    app.finish();
    Fixture {
        app,
        dynamic,
        entity,
        stable,
        observer,
    }
}

fn write_temperature(fixture: &mut Fixture, value: i32) {
    fixture
        .dynamic
        .write_field(
            fixture.app.world_mut(),
            fixture.entity,
            THERMAL,
            FieldId::new(1),
            FieldValue::I32(value),
        )
        .expect("写入温度字段");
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

fn projected_presentation_value(
    local: &LocalProjection,
    entity: StableEntityId,
    alias: &str,
) -> Option<f32> {
    local
        .state()
        .entity(entity)?
        .components
        .iter()
        .flat_map(|component| component.presentation.iter())
        .find(|field| field.alias == alias)
        .map(|field| field.value)
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "值 {actual} 应接近 {expected}"
    );
}

fn close_with(actual: f32, expected: f32, message: &str) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "{message}：值 {actual} 应接近 {expected}"
    );
}

#[test]
fn fixed_post_update_samples_authoritative_tick_and_never_duplicates_history() {
    let mut f = fixture();
    f.app.update(); // 初始化时钟，本帧没有固定步
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 0);
    let stable = f.stable;

    let (temperature_id, setpoint_id) = {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.observer(), f.observer);
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.tracked_entity_count(), 0);
        (
            alias_short_id(local.catalog(), "temperature_c"),
            alias_short_id(local.catalog(), "setpoint_c"),
        )
    };
    let initial = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(0.0)
        .unwrap();
    assert!(
        initial.samples.is_empty(),
        "没有固定步时不得伪造或追加历史样本"
    );
    assert!(initial.expired.is_empty());
    assert_eq!(
        f.app
            .world()
            .resource::<LocalProjection>()
            .last_sampled_tick(),
        None
    );

    // 固定步 1 完成后按权威 SimulationState tick 采样。
    f.app.update();
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 1);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(1));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
    }
    let at_one = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.0)
        .unwrap();
    close(sample_value(&at_one, stable, temperature_id).unwrap(), 20.0);
    close(sample_value(&at_one, stable, setpoint_id).unwrap(), 20.5);

    // 固定步 2 前写入新温度，验证显示值与线性/阶跃解析。
    write_temperature(&mut f, 20_250);
    f.app.update();
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
    let mid = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.5)
        .unwrap();
    let mid_temperature = mid
        .samples
        .iter()
        .find(|sample| sample.entity == stable && sample.field == temperature_id)
        .expect("温度插值样本");
    close(mid_temperature.value, 20.125);
    assert_eq!(mid_temperature.resolution, SampleResolution::Interpolated);
    let mid_setpoint = mid
        .samples
        .iter()
        .find(|sample| sample.entity == stable && sample.field == setpoint_id)
        .expect("目标温度阶跃样本");
    close(mid_setpoint.value, 20.5);
    assert_eq!(mid_setpoint.resolution, SampleResolution::Stepped);

    // 采样只读，不反写投影状态，也不追加历史。
    let state_before = {
        let local = f.app.world().resource::<LocalProjection>();
        local.state().clone()
    };
    let mid_again = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.5)
        .unwrap();
    assert_eq!(mid_again, mid);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.state(), &state_before);
        assert_eq!(local.history_len(stable, temperature_id), 2);
        assert_eq!(local.history_len(stable, setpoint_id), 2);
    }

    // 同一权威 tick 重复进入固定/渲染阶段绝不重复追加历史。
    f.app.world_mut().run_schedule(FixedPostUpdate);
    f.app.world_mut().run_schedule(PostUpdate);
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
        assert_eq!(local.last_sampled_tick(), Some(2));
        assert_eq!(local.history_len(stable, temperature_id), 2);
        assert_eq!(local.history_len(stable, setpoint_id), 2);
        assert_eq!(local.tracked_entity_count(), 1);
    }
}

#[test]
fn post_update_clears_revocation_owner_entity_and_disconnect_without_fixed_step() {
    let mut f = fixture();
    let stable = f.stable;
    let observer = f.observer;
    f.app.update(); // 初始化时钟
    f.app.update(); // tick 1
    f.app.update(); // tick 2
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);

    let (temperature_id, setpoint_id) = {
        let local = f.app.world().resource::<LocalProjection>();
        (
            alias_short_id(local.catalog(), "temperature_c"),
            alias_short_id(local.catalog(), "setpoint_c"),
        )
    };
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.history_len(stable, temperature_id), 2);
        assert_eq!(local.history_len(stable, setpoint_id), 2);
    }
    let _ = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(2.0)
        .unwrap();
    let session_before = f
        .app
        .world()
        .resource::<LocalProjection>()
        .session()
        .expect("初始会话");
    assert!(f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .revoke_owner(stable, observer));

    // 不运行固定步，仅运行 PostUpdate：立即撤下 owner 字段并清掉旧历史。
    f.app.world_mut().run_schedule(PostUpdate);
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(2));
        assert_eq!(local.catalog().len(), 1);
        assert!(local
            .catalog()
            .entries()
            .iter()
            .all(|entry| entry.alias == "temperature_c"));
        assert_eq!(local.history_len(stable, setpoint_id), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        let cached = local.latest_batch().expect("PostUpdate 应刷新缓存结果");
        assert!(cached.samples.is_empty());
        assert!(cached.expired.is_empty());
    }
    let old_render = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.5)
        .unwrap();
    assert!(
        old_render.samples.is_empty(),
        "撤权后不得继续用旧代次历史插值"
    );
    assert!(old_render.expired.is_empty());

    // 所有权重新授予：旧历史不复活，无固定步时仍保持清空。
    assert!(f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .set_owner(stable, Some(observer)));
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
        assert_eq!(local.tracked_entity_count(), 0);
    }
    let before_step = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(2.0)
        .unwrap();
    assert!(before_step.samples.is_empty());
    assert!(before_step.expired.is_empty());

    // 重新授权后的下一个已完成固定步才建立新代次样本。
    f.app.update(); // tick 3
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 3);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(3));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
    }
    let restored = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(3.0)
        .unwrap();
    close(
        sample_value(&restored, stable, temperature_id).unwrap(),
        20.0,
    );
    close(sample_value(&restored, stable, setpoint_id).unwrap(), 20.5);

    // 断线控制立即清空，不依赖固定步或下一帧。
    {
        let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
        local.disconnect();
        assert_eq!(local.session(), None);
        assert_eq!(local.catalog().len(), 0);
        assert_eq!(local.public_catalog_version(), None);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    let disconnected = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(3.0)
        .unwrap();
    assert_eq!(disconnected.session, None);
    assert_eq!(disconnected.public_catalog_version, None);
    assert!(disconnected.samples.is_empty());
    assert!(disconnected.expired.is_empty());
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert!(local.last_error().is_none());
        assert_eq!(local.tracked_entity_count(), 0);
        assert!(local.catalog().is_empty());
    }

    // 显式重连生成新会话，旧历史不参与新会话；重新订阅/授权后恢复采样。
    let new_session = {
        let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
        let session = local.connect().expect("显式重连");
        assert_ne!(session, session_before);
        assert!(local.subscribe(stable));
        assert!(local.set_owner(stable, Some(observer)));
        session
    };
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.session(), Some(new_session));
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
    }
    f.app.update(); // tick 4 固定步重新开始历史
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 4);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(4));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
    }

    // 实体离开 World：无固定步 PostUpdate 也立即清理其投影与历史。
    f.app.world_mut().despawn(f.entity);
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert!(local.state().entity(stable).is_none());
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    let gone = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(4.0)
        .unwrap();
    assert!(gone.samples.is_empty());
    assert!(gone.expired.is_empty());
}

#[test]
fn empty_catalog_missing_entity_and_projection_error_fail_closed_then_recover() {
    let compiled = compiled_incubator();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(TimeUpdateStrategy::FixedTimesteps(1));
    let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
        .expect("安装真实无空间温控运行时");
    let observer = ObserverId::new(9);
    app.add_plugins(LocalProjectionPlugin::new(
        compiled,
        dynamic.clone(),
        observer,
    ));
    app.finish();
    app.update(); // 初始化时钟并运行 PostUpdate（无订阅）

    {
        let local = app.world().resource::<LocalProjection>();
        assert!(local.catalog().is_empty());
        assert_eq!(local.catalog().len(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
    }
    let empty_batch = app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(0.0)
        .unwrap();
    assert!(empty_batch.samples.is_empty());
    assert!(empty_batch.expired.is_empty());

    // 订阅/拥有一个不存在的稳定实体：目录非空但无匹配实体，采样保持为空且不建历史。
    let missing = StableEntityId(999);
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.subscribe(missing));
        assert!(local.set_owner(missing, Some(observer)));
    }
    app.world_mut().run_schedule(PostUpdate);
    {
        let local = app.world().resource::<LocalProjection>();
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.state().entities().count(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
    }
    let missing_batch = app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(0.0)
        .unwrap();
    assert!(missing_batch.samples.is_empty());
    assert!(missing_batch.expired.is_empty());
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.unsubscribe(missing));
        assert!(local.disown(missing));
    }

    // 生成真实实体并运行一个固定步，得到有效历史。
    let (_entity, stable) = dynamic
        .spawn_from_prototype(app.world_mut(), "lab:incubator")
        .expect("生成温控实体");
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.subscribe(stable));
        assert!(local.set_owner(stable, Some(observer)));
    }
    app.world_mut().run_schedule(PostUpdate);
    app.update(); // tick 1
    assert_eq!(sim_state(app.world()).unwrap().tick(), 1);
    let temperature_id = temperature_id_from(app.world().resource::<LocalProjection>());
    let setpoint_id = setpoint_id_from(app.world().resource::<LocalProjection>());
    {
        let local = app.world().resource::<LocalProjection>();
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
    }
    let _ = app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.0)
        .unwrap();

    // 注入重复稳定身份，使投影刷新失败：必须失败关闭并清空目录、状态与历史。
    let duplicate = app.world_mut().spawn(StableEntityId(stable.0)).id();
    app.world_mut().run_schedule(PostUpdate);
    let expected =
        LocalProjectionError::Projection(ProjectionError::DuplicateStableEntityId(stable));
    {
        let local = app.world().resource::<LocalProjection>();
        assert_eq!(local.last_error(), Some(&expected));
        assert_eq!(local.session(), None);
        assert!(local.catalog().is_empty());
        assert_eq!(local.public_catalog_version(), None);
        assert_eq!(local.state().entities().count(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(!local.subscribe(stable));
        assert!(!local.set_owner(stable, Some(observer)));
        assert!(!local.grant_owner(stable, observer));
        assert_eq!(local.sample_at(1.0).unwrap_err(), expected);
    }

    // 修正输入后必须显式重连并重新授权；不能静默恢复或沿用旧历史。
    app.world_mut().despawn(duplicate);
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        local.connect().expect("错误修正后显式重连");
        assert!(local.subscribe(stable));
        assert!(local.set_owner(stable, Some(observer)));
    }
    app.world_mut().run_schedule(PostUpdate);
    {
        let local = app.world().resource::<LocalProjection>();
        assert!(local.last_error().is_none());
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    app.update(); // tick 2 重新采样
    assert_eq!(sim_state(app.world()).unwrap().tick(), 2);
    {
        let local = app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(2));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
        assert!(local.last_error().is_none());
    }
    let recovered = app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(2.0)
        .unwrap();
    close(
        sample_value(&recovered, stable, temperature_id).unwrap(),
        20.0,
    );
    close(sample_value(&recovered, stable, setpoint_id).unwrap(), 20.5);

    // 取消全部订阅后目录变空：无固定步也必须清掉历史且采样不返回旧值。
    {
        let mut local = app.world_mut().resource_mut::<LocalProjection>();
        assert!(local.unsubscribe(stable));
        assert!(local.disown(stable));
    }
    app.world_mut().run_schedule(PostUpdate);
    {
        let local = app.world().resource::<LocalProjection>();
        assert!(local.catalog().is_empty());
        assert_eq!(local.state().entities().count(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    let cleared = app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(2.0)
        .unwrap();
    assert!(cleared.samples.is_empty());
    assert!(cleared.expired.is_empty());
}

fn temperature_id_from(local: &LocalProjection) -> FieldShortId {
    alias_short_id(local.catalog(), "temperature_c")
}

fn setpoint_id_from(local: &LocalProjection) -> FieldShortId {
    alias_short_id(local.catalog(), "setpoint_c")
}

#[test]
fn client_replica_cannot_install_or_call_local_authority() {
    let compiled = compiled_incubator();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(SimulationRole::ClientReplica);
    let dynamic = DynamicWorld::bind(app.world_mut(), compiled.definition()).expect("绑定动态定义");
    let observer = ObserverId::new(1);
    let error = match LocalProjection::new(app.world_mut(), &compiled, &dynamic, observer) {
        Ok(_) => panic!("客户端副本不得构造单机权威直通投影"),
        Err(error) => error,
    };
    assert_eq!(
        error,
        LocalProjectionError::RoleNotAuthority(SimulationRole::ClientReplica)
    );
    let plugin = LocalProjectionPlugin::new(compiled, dynamic, observer);
    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        app.add_plugins(plugin);
    }));
    assert!(rejected.is_err(), "客户端副本不得安装单机直通插件");

    // 已安装的权威资源在角色被改为副本后由守卫系统关闭，控制与采样均收紧。
    let mut f = fixture();
    f.app.update();
    assert!(f
        .app
        .world()
        .resource::<LocalProjection>()
        .session()
        .is_some());
    let stable = f.stable;
    let observer = f.observer;
    f.app
        .world_mut()
        .insert_resource(SimulationRole::ClientReplica);
    f.app.world_mut().run_schedule(PreUpdate);
    let expected = LocalProjectionError::RoleNotAuthority(SimulationRole::ClientReplica);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_error(), Some(&expected));
        assert_eq!(local.session(), None);
        assert!(local.catalog().is_empty());
        assert_eq!(local.tracked_entity_count(), 0);
    }
    {
        let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
        assert!(!local.subscribe(stable));
        assert!(!local.set_owner(stable, Some(observer)));
        assert_eq!(local.connect().unwrap_err(), expected);
        assert_eq!(local.sample_at(1.0).unwrap_err(), expected);
    }
}

fn assert_delivery_acked(local: &LocalProjection, observer: ObserverId) {
    let status = local
        .projection()
        .delivery_status(observer)
        .expect("直通观察者应保持连接");
    assert_eq!(status.unacknowledged_frames, 0);
    assert_eq!(status.last_acknowledged, status.last_generated);
}

#[test]
fn repeated_visibility_cycles_acknowledge_frames_and_preserve_expired_cache() {
    let mut f = fixture();
    let stable = f.stable;
    let observer = f.observer;
    f.app.update(); // 初始化时钟
    f.app.update(); // tick 1
    let mut tick = sim_state(f.app.world()).unwrap().tick();
    assert_eq!(tick, 1);
    let (temperature_id, setpoint_id) = {
        let local = f.app.world().resource::<LocalProjection>();
        assert_delivery_acked(local, observer);
        (
            alias_short_id(local.catalog(), "temperature_c"),
            alias_short_id(local.catalog(), "setpoint_c"),
        )
    };

    // 反复整实体离开/进入与仅所有权离开/进入，每次同步都必须确认本地帧，
    // 让 Projection 回收已确认墓碑而不是无界积累。
    for cycle in 0..12 {
        if cycle % 2 == 0 {
            {
                let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
                assert!(local.unsubscribe(stable));
                assert!(local.disown(stable));
            }
            f.app.world_mut().run_schedule(PostUpdate);
            {
                let local = f.app.world().resource::<LocalProjection>();
                assert!(local.catalog().is_empty());
                assert_eq!(local.state().entities().count(), 0);
                assert_eq!(local.tracked_entity_count(), 0);
                assert_eq!(local.history_len(stable, temperature_id), 0);
                assert_eq!(local.history_len(stable, setpoint_id), 0);
                assert_delivery_acked(local, observer);
            }
            {
                let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
                assert!(local.subscribe(stable));
                assert!(local.set_owner(stable, Some(observer)));
            }
            f.app.world_mut().run_schedule(PostUpdate);
            {
                let local = f.app.world().resource::<LocalProjection>();
                assert_eq!(local.catalog().len(), 2);
                assert_eq!(local.history_len(stable, temperature_id), 0);
                assert_eq!(local.history_len(stable, setpoint_id), 0);
                assert_delivery_acked(local, observer);
            }
        } else {
            {
                let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
                assert!(local.disown(stable));
            }
            f.app.world_mut().run_schedule(PostUpdate);
            {
                let local = f.app.world().resource::<LocalProjection>();
                assert_eq!(local.catalog().len(), 1);
                assert_eq!(local.history_len(stable, temperature_id), 0);
                assert_eq!(local.history_len(stable, setpoint_id), 0);
                assert_delivery_acked(local, observer);
            }
            {
                let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
                assert!(local.set_owner(stable, Some(observer)));
            }
            f.app.world_mut().run_schedule(PostUpdate);
            {
                let local = f.app.world().resource::<LocalProjection>();
                assert_eq!(local.catalog().len(), 2);
                assert_eq!(local.history_len(stable, temperature_id), 0);
                assert_eq!(local.history_len(stable, setpoint_id), 0);
                assert_delivery_acked(local, observer);
            }
        }
        f.app.update();
        tick = sim_state(f.app.world()).unwrap().tick();
        assert_eq!(tick, 1 + u64::try_from(cycle).unwrap() + 1);
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(tick));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
        assert_delivery_acked(local, observer);
    }

    // 尚未交给 Godot 的过期字段在 PostUpdate 缓存刷新后仍必须保留，且重复采样
    // 不会消费或伪造样本。
    let render_future = f64::from(u32::try_from(tick + 200).unwrap());
    let expired_batch = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(render_future)
        .unwrap();
    assert!(expired_batch.samples.is_empty());
    assert_eq!(expired_batch.expired.len(), 2);
    let expired_before = expired_batch.expired.clone();
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        let cached = local.latest_batch().expect("PostUpdate 应刷新缓存");
        assert_eq!(cached.render_tick, render_future);
        assert_eq!(cached.expired, expired_before);
        assert!(cached.samples.is_empty());
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
        assert_delivery_acked(local, observer);
    }
    f.app.world_mut().run_schedule(FixedPostUpdate);
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(tick));
        let cached = local.latest_batch().expect("缓存仍应存在");
        assert_eq!(cached.expired, expired_before);
        assert!(cached.samples.is_empty());
    }
    let expired_again = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(render_future)
        .unwrap();
    assert_eq!(expired_again.expired, expired_before);
    assert!(expired_again.samples.is_empty());
}

#[derive(Resource, Default)]
struct MidStepProbe {
    entries: Vec<MidStepEntry>,
}

struct MidStepEntry {
    in_step: bool,
    simulation_tick: Option<u64>,
    refresh_error: Option<String>,
    catalog_len: usize,
    history_len: usize,
    session_present: bool,
    projected_temperature: Option<f32>,
}

fn probe_mid_step(world: &mut World) {
    let (in_step, simulation_tick) = match sim_state(world) {
        Some(state) => (state.in_step(), Some(state.tick())),
        None => (false, None),
    };
    world.resource_scope(|world, mut local: Mut<LocalProjection>| {
        let refresh_error = local.refresh(&*world).err().map(|error| error.to_string());
        let projected_temperature = local.state().entities().next().and_then(|entity| {
            entity
                .components
                .iter()
                .flat_map(|component| component.presentation.iter())
                .find(|field| field.alias == "temperature_c")
                .map(|field| field.value)
        });
        let history_len = local.state().entities().next().map_or(0, |entity| {
            local
                .catalog()
                .entries()
                .iter()
                .find(|entry| entry.alias == "temperature_c")
                .map_or(0, |entry| local.history_len(entity.id, entry.short_id))
        });
        world
            .resource_mut::<MidStepProbe>()
            .entries
            .push(MidStepEntry {
                in_step,
                simulation_tick,
                refresh_error,
                catalog_len: local.catalog().len(),
                history_len,
                session_present: local.session().is_some(),
                projected_temperature,
            });
    });
}

#[test]
fn mid_step_publication_is_suppressed_even_after_simulate_commit() {
    let mut f = fixture_with_setup(Budget::default(), |app| {
        app.init_resource::<MidStepProbe>();
        app.add_systems(
            FixedUpdate,
            probe_mid_step
                .after(RuntimeSet::SimulateCommit)
                .before(RuntimeSet::ReactionCommit),
        );
    });
    let stable = f.stable;
    f.app.update(); // 初始化时钟
    for expected in 1..=6 {
        f.app.update();
        assert_eq!(sim_state(f.app.world()).unwrap().tick(), expected);
    }
    let entries = &f.app.world().resource::<MidStepProbe>().entries;
    assert_eq!(entries.len(), 6);
    assert!(entries.iter().all(|entry| entry.in_step));
    assert!(entries.iter().all(|entry| entry.refresh_error.is_none()));
    let mid = entries.last().expect("第 6 步中段探针");
    assert_eq!(mid.simulation_tick, Some(5));
    assert!(mid.session_present);
    assert_eq!(mid.catalog_len, 2);
    assert_eq!(mid.history_len, 5, "步中不得追加第 6 步样本");
    close_with(
        mid.projected_temperature.expect("投影展示值"),
        20.0,
        "步中刷新不得发布已提交但尚未完成固定步的 20.25 值",
    );

    let temperature_id = {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(6));
        assert_eq!(
            local.history_len(stable, alias_short_id(local.catalog(), "temperature_c")),
            6
        );
        close_with(
            projected_presentation_value(local, stable, "temperature_c").unwrap(),
            20.25,
            "固定步完成后才发布提交值",
        );
        alias_short_id(local.catalog(), "temperature_c")
    };
    let batch = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(6.0)
        .unwrap();
    close_with(
        sample_value(&batch, stable, temperature_id).unwrap(),
        20.25,
        "第 6 步采样",
    );
}

#[test]
fn paused_authority_still_revokes_without_fixed_step_and_resumes_sampling() {
    let mut f = fixture();
    let stable = f.stable;
    let observer = f.observer;
    f.app.update(); // 初始化时钟
    f.app.update(); // tick 1
    f.app.update(); // tick 2
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
    let (temperature_id, setpoint_id) = {
        let local = f.app.world().resource::<LocalProjection>();
        (
            alias_short_id(local.catalog(), "temperature_c"),
            alias_short_id(local.catalog(), "setpoint_c"),
        )
    };
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.history_len(stable, temperature_id), 2);
        assert_eq!(local.history_len(stable, setpoint_id), 2);
    }

    assert!(simulation::pause(f.app.world_mut()));
    {
        let state = sim_state(f.app.world()).unwrap();
        assert!(state.is_paused());
        assert!(state.fault().is_none());
        assert!(!state.in_step());
    }
    assert!(f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .revoke_owner(stable, observer));
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
        assert_eq!(local.catalog().len(), 1);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        assert!(local.last_error().is_none());
    }

    assert!(f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .set_owner(stable, Some(observer)));
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.catalog().len(), 2);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
    }
    // 暂停状态下固定阶段即使运行也不推进权威 tick，不伪造新样本。
    f.app.update();
    {
        let state = sim_state(f.app.world()).unwrap();
        assert_eq!(state.tick(), 2);
        assert!(state.is_paused());
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.history_len(stable, setpoint_id), 0);
        assert!(local.last_error().is_none());
    }
    assert!(simulation::resume(f.app.world_mut()));
    f.app.update();
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 3);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_sampled_tick(), Some(3));
        assert_eq!(local.history_len(stable, temperature_id), 1);
        assert_eq!(local.history_len(stable, setpoint_id), 1);
        assert!(local.last_error().is_none());
    }
    let resumed = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(3.0)
        .unwrap();
    close_with(
        sample_value(&resumed, stable, temperature_id).unwrap(),
        20.0,
        "恢复后重新采样",
    );
    close_with(
        sample_value(&resumed, stable, setpoint_id).unwrap(),
        20.5,
        "恢复后重新采样",
    );
}

#[test]
fn fault_without_fixed_step_clears_everything_and_blocks_reconnect() {
    let mut f = fixture();
    let stable = f.stable;
    f.app.update();
    f.app.update();
    f.app.update();
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);
    let temperature_id = {
        let local = f.app.world().resource::<LocalProjection>();
        alias_short_id(local.catalog(), "temperature_c")
    };
    let _ = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(2.0)
        .unwrap();
    assert!(f
        .app
        .world()
        .resource::<LocalProjection>()
        .latest_batch()
        .is_some());

    let message = "host reported fault without fixed step";
    let expected = RuntimeFault::Host(message.into());
    let expected_error = LocalProjectionError::SimulationFault(expected.clone());
    f.app
        .world_mut()
        .resource_mut::<SimulationState>()
        .fail_host(message);
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 2);

    // 仅运行 PostUpdate（无固定步）也必须失败关闭。
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_error(), Some(&expected_error));
        assert_eq!(local.simulation_fault(), Some(&expected));
        assert_eq!(local.session(), None);
        assert!(local.catalog().is_empty());
        assert_eq!(local.public_catalog_version(), None);
        assert_eq!(local.state().entities().count(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.last_sampled_tick(), None);
        assert!(local.latest_batch().is_none());
    }
    f.app
        .world_mut()
        .resource_scope(|world, mut local: Mut<LocalProjection>| {
            assert_eq!(local.sample_at(2.0).unwrap_err(), expected_error);
            assert_eq!(local.connect().unwrap_err(), expected_error);
            assert_eq!(local.refresh(&*world).unwrap_err(), expected_error);
            local.disconnect();
            assert_eq!(local.connect().unwrap_err(), expected_error);
            assert_eq!(local.session(), None);
            assert!(local.catalog().is_empty());
            assert_eq!(local.state().entities().count(), 0);
            assert_eq!(local.history_len(stable, temperature_id), 0);
            assert!(local.latest_batch().is_none());
            assert_eq!(local.simulation_fault(), Some(&expected));
        });
    f.app.world_mut().run_schedule(FixedPostUpdate);
    f.app.world_mut().run_schedule(PostUpdate);
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_error(), Some(&expected_error));
        assert_eq!(local.session(), None);
        assert!(local.catalog().is_empty());
        assert_eq!(local.tracked_entity_count(), 0);
    }
}

#[test]
fn real_runtime_fault_clears_in_step_state_and_cannot_reconnect() {
    let budget = Budget {
        max_subjects: 1,
        ..Budget::default()
    };
    let mut f = fixture_with_budget(budget);
    let stable = f.stable;
    f.app.update();
    f.app.update();
    assert_eq!(sim_state(f.app.world()).unwrap().tick(), 1);
    let temperature_id = {
        let local = f.app.world().resource::<LocalProjection>();
        alias_short_id(local.catalog(), "temperature_c")
    };
    let _ = f
        .app
        .world_mut()
        .resource_mut::<LocalProjection>()
        .sample_at(1.0)
        .unwrap();

    let (_second_entity, _second_stable) = f
        .dynamic
        .spawn_from_prototype(f.app.world_mut(), "lab:incubator")
        .expect("生成第二个温控实体以触发主体预算故障");
    f.app.update();
    let expected = RuntimeFault::BudgetExceeded {
        stage: RuntimeStage::Observe,
        resource: "subjects",
        limit: 1,
        actual: 2,
    };
    let expected_error = LocalProjectionError::SimulationFault(expected.clone());
    {
        let state = sim_state(f.app.world()).unwrap();
        assert_eq!(state.fault(), Some(&expected));
        assert_eq!(state.tick(), 1);
        assert!(
            state.in_step(),
            "观察阶段故障保留 in_step；直通必须优先处理故障而非当作步中跳过"
        );
    }
    {
        let local = f.app.world().resource::<LocalProjection>();
        assert_eq!(local.last_error(), Some(&expected_error));
        assert_eq!(local.simulation_fault(), Some(&expected));
        assert_eq!(local.session(), None);
        assert!(local.catalog().is_empty());
        assert_eq!(local.public_catalog_version(), None);
        assert_eq!(local.state().entities().count(), 0);
        assert_eq!(local.tracked_entity_count(), 0);
        assert_eq!(local.history_len(stable, temperature_id), 0);
        assert_eq!(local.last_sampled_tick(), None);
        assert!(local.latest_batch().is_none());
    }
    assert!(!simulation::resume(f.app.world_mut()));
    f.app.world_mut().run_schedule(PostUpdate);
    f.app.world_mut().run_schedule(FixedPostUpdate);
    f.app
        .world_mut()
        .resource_scope(|world, mut local: Mut<LocalProjection>| {
            assert_eq!(local.sample_at(1.0).unwrap_err(), expected_error);
            assert_eq!(local.connect().unwrap_err(), expected_error);
            assert_eq!(local.refresh(&*world).unwrap_err(), expected_error);
            local.disconnect();
            assert_eq!(local.connect().unwrap_err(), expected_error);
            assert_eq!(local.session(), None);
            assert!(local.catalog().is_empty());
            assert_eq!(local.state().entities().count(), 0);
            assert_eq!(local.tracked_entity_count(), 0);
            assert_eq!(local.history_len(stable, temperature_id), 0);
            assert!(local.latest_batch().is_none());
            assert_eq!(local.simulation_fault(), Some(&expected));
        });
}

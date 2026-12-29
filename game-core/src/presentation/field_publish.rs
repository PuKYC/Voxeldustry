//! 授权表现字段帧发布：把本地直通投影 / 远端投影的授权目录与批量采样结果
//! 发布到 [`ClientBridge`] 的会话隔离字段单槽。
//!
//! - 宿主通过 [`install_field_publish`] 把 [`FieldPublishTarget`] 与发布系统装配
//!   到 `Last`：本地投影的 `PostUpdate` 同步与远端投影的 `PostUpdate` 同步都在
//!   此之前完成，因此断开、撤权、目录切换能在当帧被观察并替换旧展示；
//! - 当前来源优先 [`LocalProjection`]，其次（`net` feature）[`RemoteProjection`]；
//!   两者都不存在时立即向单槽写入显式清空帧；
//! - 任何错误、断线、未授权（无会话/无公共目录版本/目录与批次不一致）都立即
//!   把单槽替换为 [`FieldFrame::clear`] 显式清空帧，不发布未授权状态；
//! - [`FieldFrameSource`] 是两类来源共用并预留给后续投影实现的发布接口。

use std::sync::Arc;

use bevy::prelude::*;
use game_engine::bridge::{FieldFrame, FieldFrameSlot};
use game_engine::presentation::field_samples::{FieldCatalog, SampleBatch};
use game_engine::projection::ObserverId;

use super::field_bridge::FieldBatch;
use super::local_projection::LocalProjection;
#[cfg(feature = "net")]
use super::remote_projection::RemoteProjection;

/// 字段发布目标资源：持有与 `ClientBridge` 共享的字段单槽句柄。
#[derive(Resource, Clone)]
pub struct FieldPublishTarget(pub FieldFrameSlot);

/// 授权字段帧源接口：本地直通投影与远端投影共用，后续投影实现可直接接入。
pub trait FieldFrameSource {
    /// 采样当前已授权字段帧；`None` 表示无授权会话/断线/失败关闭，发布方必须
    /// 立即向单槽写入显式清空帧。
    fn sample_field_frame(&mut self) -> Option<FieldFrame>;
}

fn frame_from_field_batch(
    catalog: FieldCatalog,
    batch: FieldBatch,
    expected_observer: Option<ObserverId>,
) -> Option<FieldFrame> {
    let session = batch.session?;
    let public_catalog_version = batch.public_catalog_version?;
    if catalog.public_catalog_version() != Some(public_catalog_version)
        || batch.catalog_version != catalog.version()
    {
        return None;
    }
    if let Some(expected) = expected_observer {
        if batch.observer != expected {
            return None;
        }
    }
    Some(FieldFrame {
        catalog,
        batch: SampleBatch {
            catalog_version: batch.catalog_version,
            render_tick: batch.render_tick,
            samples: batch.samples,
            expired: batch.expired,
        },
        observer: batch.observer,
        session: Some(session),
        public_catalog_version: Some(public_catalog_version),
    })
}

/// 从 [`LocalProjection`] 当前授权状态采样并构造一帧。
///
/// 任何错误/断线/未授权或采样期间状态变化都返回 `None`，调用方必须撤销旧帧，
/// 禁止发布可能已撤权的旧目录或旧批次。
pub fn local_projection_frame(local: &mut LocalProjection, render_tick: f64) -> Option<FieldFrame> {
    if local.last_error().is_some() {
        return None;
    }
    let session = local.session()?;
    let public_catalog_version = local.public_catalog_version()?;
    let observer = local.observer();
    let catalog = local.catalog().clone();
    if catalog.public_catalog_version() != Some(public_catalog_version) {
        return None;
    }
    let batch = local.sample_at(render_tick).ok()?;
    if local.last_error().is_some()
        || local.session() != Some(session)
        || local.public_catalog_version() != Some(public_catalog_version)
        || local.observer() != observer
        || batch.observer != observer
        || batch.session != Some(session)
        || batch.public_catalog_version != Some(public_catalog_version)
        || local.catalog() != &catalog
    {
        return None;
    }
    frame_from_field_batch(catalog, batch, Some(observer))
}

impl FieldFrameSource for LocalProjection {
    fn sample_field_frame(&mut self) -> Option<FieldFrame> {
        let render_tick = self.last_sampled_tick().unwrap_or(0) as f64;
        local_projection_frame(self, render_tick)
    }
}

/// 从 [`RemoteProjection`] 当前授权状态采样并构造一帧。
///
/// 断线/失败关闭/未授权或采样期间目录变化都返回 `None`，调用方必须撤销旧帧。
#[cfg(feature = "net")]
pub fn remote_projection_frame(remote: &mut RemoteProjection) -> Option<FieldFrame> {
    if remote.last_error().is_some() {
        return None;
    }
    let public_catalog_version = remote.public_catalog_version()?;
    let catalog = remote.catalog().clone();
    if catalog.public_catalog_version() != Some(public_catalog_version) {
        return None;
    }
    let batch = remote.sample_now().ok()?;
    if remote.last_error().is_some()
        || remote.public_catalog_version() != Some(public_catalog_version)
        || remote.catalog() != &catalog
    {
        return None;
    }
    frame_from_field_batch(catalog, batch, None)
}

#[cfg(feature = "net")]
impl FieldFrameSource for RemoteProjection {
    fn sample_field_frame(&mut self) -> Option<FieldFrame> {
        remote_projection_frame(self)
    }
}

/// 从任意字段源采样并发布；错误/断线/未授权立即替换为显式清空帧。
pub fn publish_field_frame_source<S: FieldFrameSource>(
    slot: &FieldFrameSlot,
    source: &mut S,
) -> bool {
    match source.sample_field_frame() {
        Some(frame) => slot.publish(Arc::new(frame)),
        None => {
            slot.revoke();
            false
        }
    }
}

/// 直接采样并发布 [`LocalProjection`]（宿主系统与测试共用的同一路径）。
pub fn publish_local_projection(
    slot: &FieldFrameSlot,
    local: &mut LocalProjection,
    render_tick: f64,
) -> bool {
    match local_projection_frame(local, render_tick) {
        Some(frame) => slot.publish(Arc::new(frame)),
        None => {
            slot.revoke();
            false
        }
    }
}

#[cfg(not(feature = "net"))]
fn publish_field_frames(target: Res<FieldPublishTarget>, local: Option<ResMut<LocalProjection>>) {
    match local {
        Some(mut local) => {
            publish_field_frame_source(&target.0, &mut *local);
        }
        None => target.0.revoke(),
    }
}

#[cfg(feature = "net")]
fn publish_field_frames(
    target: Res<FieldPublishTarget>,
    local: Option<ResMut<LocalProjection>>,
    remote: Option<ResMut<RemoteProjection>>,
) {
    if let Some(mut local) = local {
        publish_field_frame_source(&target.0, &mut *local);
    } else if let Some(mut remote) = remote {
        publish_field_frame_source(&target.0, &mut *remote);
    } else {
        target.0.revoke();
    }
}

/// 在宿主 `App` 中装配 `Last` 字段发布系统。
///
/// 本地投影与远端投影的同步都在 `PostUpdate` 完成，本系统在 `Last` 读取最新
/// 授权状态：正常时原子发布新帧；断开、撤权、目录切换当帧替换旧展示；错误、
/// 未授权或投影资源缺失时立即写入显式清空帧。
pub fn install_field_publish(app: &mut App, slot: FieldFrameSlot) {
    if let Some(mut target) = app.world_mut().get_resource_mut::<FieldPublishTarget>() {
        target.0 = slot;
    } else {
        app.insert_resource(FieldPublishTarget(slot));
        app.add_systems(Last, publish_field_frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::time::{Fixed, TimeUpdateStrategy};
    use game_engine::definition::{
        CompiledSimulation, DeclarationFile, HostAuthorization, RuleCapabilities,
    };
    use game_engine::identity::StableEntityId;
    use game_engine::modding::{preflight_api4, ManifestInput};
    use game_engine::projection::ObserverId;
    use game_engine::simulation::{self, Budget};

    use crate::presentation::local_projection::{LocalProjection, LocalProjectionPlugin};
    use crate::spec::ClientBridge;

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
        stable: StableEntityId,
        observer: ObserverId,
        bridge: ClientBridge,
    }

    fn fixture() -> Fixture {
        let compiled = compiled_incubator();
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.insert_resource(TimeUpdateStrategy::FixedTimesteps(1));
        let dynamic = simulation::install(&mut app, compiled.clone(), Budget::default())
            .expect("安装真实无空间温控运行时");
        let (_entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "lab:incubator")
            .expect("生成无空间温控实体");
        let observer = ObserverId::new(1);
        app.add_plugins(LocalProjectionPlugin::new(compiled, dynamic, observer));
        {
            let mut local = app.world_mut().resource_mut::<LocalProjection>();
            assert!(local.subscribe(stable));
            assert!(local.set_owner(stable, Some(observer)));
        }
        let bridge = ClientBridge::new(1);
        install_field_publish(&mut app, bridge.field_frame_slot());
        app.finish();
        Fixture {
            app,
            stable,
            observer,
            bridge,
        }
    }

    #[test]
    fn last_publishes_authorized_frame_and_emits_explicit_clear_on_disconnect_and_error() {
        let mut f = fixture();
        f.app.update(); // 初始化时钟
        f.app.update(); // tick 1

        let frame = f
            .bridge
            .take_field_frame()
            .expect("Last 应发布本帧授权字段帧");
        assert!(!frame.is_clear());
        assert_eq!(frame.observer, f.observer);
        let session = f
            .app
            .world()
            .resource::<LocalProjection>()
            .session()
            .expect("初始会话");
        let public_version = f
            .app
            .world()
            .resource::<LocalProjection>()
            .public_catalog_version()
            .expect("公共目录版本");
        assert_eq!(frame.session, Some(session));
        assert_eq!(frame.public_catalog_version, Some(public_version));
        assert_eq!(frame.catalog.len(), 2);
        assert_eq!(frame.batch.catalog_version, frame.catalog.version());
        assert_eq!(frame.batch.samples.len(), 2);
        assert!(
            f.bridge.take_field_frame().is_none(),
            "消费后无新帧应为 None，而不是重复发布"
        );

        // 撤权：当帧发布只剩 temperature_c 的新目录与新批次，旧字段不残留。
        {
            let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
            assert!(local.revoke_owner(f.stable, f.observer));
        }
        f.app.world_mut().run_schedule(PostUpdate);
        f.app.world_mut().run_schedule(Last);
        let revoked = f
            .bridge
            .take_field_frame()
            .expect("撤权后应发布新帧覆盖旧展示");
        assert!(!revoked.is_clear());
        assert_eq!(revoked.catalog.len(), 1);
        assert!(revoked.batch.samples.is_empty());
        assert!(f.bridge.take_field_frame().is_none());

        // 真实断线：立即用显式一次性清空帧覆盖旧展示，再下次才是 None。
        f.app
            .world_mut()
            .resource_mut::<LocalProjection>()
            .disconnect();
        f.app.world_mut().run_schedule(PostUpdate);
        f.app.world_mut().run_schedule(Last);
        let cleared = f
            .bridge
            .take_field_frame()
            .expect("断线必须产生显式清空帧，而不是无新帧 None");
        assert!(cleared.is_clear());
        assert!(cleared.catalog.is_empty());
        assert!(cleared.batch.samples.is_empty());
        assert!(cleared.batch.expired.is_empty());
        assert_eq!(cleared.observer.get(), 0);
        assert_eq!(cleared.session, None);
        assert_eq!(cleared.public_catalog_version, None);
        assert!(f.bridge.take_field_frame().is_none());

        // 重连后先有合法待取帧，再用真实投影错误验证当帧清空（旧帧被覆盖）。
        {
            let mut local = f.app.world_mut().resource_mut::<LocalProjection>();
            local.connect().expect("显式重连");
            assert!(local.subscribe(f.stable));
            assert!(local.set_owner(f.stable, Some(f.observer)));
        }
        f.app.world_mut().run_schedule(PostUpdate);
        f.app.world_mut().run_schedule(Last);
        let restored = f.bridge.take_field_frame().expect("重连后应恢复发布");
        assert!(!restored.is_clear());
        // 制造真实投影错误：重复稳定身份。
        f.app.world_mut().spawn(StableEntityId(f.stable.0));
        f.app.world_mut().run_schedule(PostUpdate);
        {
            let local = f.app.world().resource::<LocalProjection>();
            assert!(local.last_error().is_some(), "重复稳定身份必须触发失败关闭");
        }
        f.app.world_mut().run_schedule(Last);
        let error_clear = f
            .bridge
            .take_field_frame()
            .expect("错误后必须立即产生显式清空帧");
        assert!(error_clear.is_clear());
        assert!(f.bridge.take_field_frame().is_none());
    }

    #[test]
    fn field_frame_slot_cross_thread_overwrite_and_revoke_emit_clear_once() {
        let mut f = fixture();
        f.app.update();
        f.app.update();
        let frame_a = f.bridge.take_field_frame().expect("先取得一帧合法授权帧");
        assert!(!frame_a.is_clear());

        let mut frame_b = (*frame_a).clone();
        frame_b.batch.render_tick = 7.0;
        let slot = f.bridge.field_frame_slot();
        assert!(slot.publish(Arc::new((*frame_a).clone())));

        // 跨线程覆盖：工作线程持有同一 Arc 共享句柄发布 B，主线程取到 B。
        let worker_slot = slot.clone();
        let worker = std::thread::spawn(move || worker_slot.publish(Arc::new(frame_b)));
        assert!(worker.join().expect("发布线程不得 panic"));
        let taken = f
            .bridge
            .take_field_frame()
            .expect("跨线程发布后应可取到最新帧");
        assert!(!taken.is_clear());
        assert_eq!(taken.batch.render_tick, 7.0);

        // 跨线程撤权：即使旧帧已被取走，也必须收到一次性显式清空帧。
        assert!(slot.publish(Arc::new((*frame_a).clone())));
        let worker_slot = slot.clone();
        let worker = std::thread::spawn(move || worker_slot.revoke());
        worker.join().expect("撤权线程不得 panic");
        let clear = f.bridge.take_field_frame().expect("撤权必须产生显式清空帧");
        assert!(clear.is_clear());
        assert!(
            f.bridge.take_field_frame().is_none(),
            "显式清空帧是一次性的，取走后应回到无新帧 None"
        );

        // 非法/未授权帧覆盖已有合法帧时也必须替换为显式清空帧。
        assert!(slot.publish(Arc::new((*frame_a).clone())));
        let mut unauthorized = (*frame_a).clone();
        unauthorized.session = None;
        assert!(!slot.publish(Arc::new(unauthorized)));
        let cleared = f
            .bridge
            .take_field_frame()
            .expect("未授权帧不得保留旧合法帧，必须显式清空");
        assert!(cleared.is_clear());
        assert!(f.bridge.take_field_frame().is_none());

        // 会话重置创建独立新单槽，旧会话句柄与新会话隔离。
        let reset = f.bridge.reset(2);
        assert!(reset.take_field_frame().is_none());
        assert!(slot.publish(Arc::new((*frame_a).clone())));
        assert!(reset.take_field_frame().is_none());
        assert!(f.bridge.take_field_frame().is_some());
    }

    #[cfg(feature = "net")]
    #[test]
    fn remote_projection_source_emits_explicit_clear_when_disconnected() {
        use std::time::Duration;

        use game_engine::presentation::field_samples::FieldSampleConfig;

        let mut remote =
            RemoteProjection::new(FieldSampleConfig::default(), 2, Duration::from_millis(16))
                .expect("构造远端投影资源");
        let bridge = ClientBridge::new(1);
        let slot = bridge.field_frame_slot();
        assert!(!publish_field_frame_source(&slot, &mut remote));
        let clear = bridge
            .take_field_frame()
            .expect("远端断连必须发布显式清空帧");
        assert!(clear.is_clear());
        assert!(bridge.take_field_frame().is_none());
    }
}

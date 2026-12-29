//! 显式可选的单机直通表现投影。
//!
//! 本模块把 `game_engine::projection` 的同一份授权投影与通用字段桥接到单机
//! Bevy 宿主，不经过任何字节序列化：
//!
//! - 宿主在装配期显式安装 [`LocalProjectionPlugin`]，传入已经验证的
//!   [`CompiledSimulation`]、绑定到同一 `World` 的 [`DynamicWorld`] 与观察者；
//!   插件拒绝客户端副本/只读世界，也不会被默认表现插件自动安装；
//! - 内部持有 [`Projection`] 与 [`FieldBatchBridge`]，授权过滤、公共字段目录、
//!   可见性代次与采样历史全部复用现有实现，不另写一套权限或插值逻辑；
//! - `FixedPostUpdate` 读取权威 [`SimulationState::tick`]，只对已完成的固定步
//!   采样一次；同一 tick 再次进入固定阶段不会重复追加历史；
//! - `PostUpdate` 每帧同步目录与投影帧并调用字段桥 `reconcile`，即使本帧没有
//!   固定步也会及时清除断线、撤权、所有权变化与实体离开后的旧历史；
//! - 失败时收紧：目录/投影/采样任一错误都会断开桥与观察者、清空目录与历史，
//!   记录错误并保持关闭，直到宿主显式调用 [`LocalProjection::connect`] 重建会话；
//! - [`LocalProjection`] 作为 Bevy 资源暴露给游戏/Godot 消费与授权控制；
//!   客户端副本不能安装该插件，运行时角色变为副本/只读也会被守卫系统关闭。

use bevy::prelude::*;
use game_engine::definition::CompiledSimulation;
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::StableEntityId;
use game_engine::input::ReadOnlySession;
use game_engine::presentation::field_samples::{
    FieldCatalog, FieldCatalogVersion, FieldSampleConfig, FieldShortId,
};
use game_engine::projection::{
    CatalogVersion, ObserverId, ProjectedState, Projection, ProjectionError, SessionId, WireError,
};
use game_engine::simulation::{RuntimeFault, SimulationState};

use crate::presentation::field_bridge::{FieldBatch, FieldBatchBridge, FieldBridgeError};
use crate::rules::SimulationRole;

/// 单机直通投影的装配/运行/采样错误。
///
/// 运行期错误会触发失败关闭：清空桥接状态、授权目录和历史并断开观察者。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalProjectionError {
    /// 投影器构造、刷新或会话操作失败。
    Projection(ProjectionError),
    /// 授权公共目录刷新失败。
    Wire(WireError),
    /// 字段桥目录、帧应用或采样失败。
    Bridge(FieldBridgeError),
    /// 权威模拟已进入故障；表现直通终端失败关闭且不能重连绕过。
    SimulationFault(RuntimeFault),
    /// 当前世界不是可采集的单机/服务端权威角色。
    RoleNotAuthority(SimulationRole),
    /// 只读会话不能安装或使用单机权威直通。
    ReadOnlySession,
}

impl std::fmt::Display for LocalProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Projection(error) => write!(f, "单机投影错误：{error}"),
            Self::Wire(error) => write!(f, "单机投影公共目录错误：{error}"),
            Self::Bridge(error) => write!(f, "单机字段桥错误：{error}"),
            Self::SimulationFault(fault) => write!(f, "权威模拟故障，单机投影已关闭：{fault}"),
            Self::RoleNotAuthority(role) => {
                write!(f, "角色 {role:?} 不能安装或调用单机权威直通")
            }
            Self::ReadOnlySession => write!(f, "只读会话不能安装或调用单机权威直通"),
        }
    }
}

impl std::error::Error for LocalProjectionError {}

impl From<ProjectionError> for LocalProjectionError {
    fn from(error: ProjectionError) -> Self {
        Self::Projection(error)
    }
}

impl From<WireError> for LocalProjectionError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

impl From<FieldBridgeError> for LocalProjectionError {
    fn from(error: FieldBridgeError) -> Self {
        Self::Bridge(error)
    }
}

impl From<RuntimeFault> for LocalProjectionError {
    fn from(fault: RuntimeFault) -> Self {
        Self::SimulationFault(fault)
    }
}

enum RuntimeGate {
    /// 无运行中固定步；携带权威 tick（未安装 `SimulationState` 时为 `None`）。
    Ready(Option<u64>),
    /// 权威固定步尚未提交完成，禁止发布任何投影/采样状态。
    InStep,
}

fn runtime_gate(world: &World) -> Result<RuntimeGate, RuntimeFault> {
    let Some(state) = world.get_resource::<SimulationState>() else {
        return Ok(RuntimeGate::Ready(None));
    };
    // 故障优先于 in_step：固定步中途失败可能保留 in_step=true，必须直接终端
    // 失败关闭，不能当作“步中跳过”掩盖故障。
    if let Some(fault) = state.fault() {
        return Err(fault.clone());
    }
    if state.in_step() {
        return Ok(RuntimeGate::InStep);
    }
    Ok(RuntimeGate::Ready(Some(state.tick())))
}

fn authority_role(world: &World) -> Result<(), LocalProjectionError> {
    let role = world
        .get_resource::<SimulationRole>()
        .copied()
        .unwrap_or_default();
    if !matches!(
        role,
        SimulationRole::OfflineAuthority | SimulationRole::ServerAuthority
    ) {
        return Err(LocalProjectionError::RoleNotAuthority(role));
    }
    if world.contains_resource::<ReadOnlySession>() {
        return Err(LocalProjectionError::ReadOnlySession);
    }
    #[cfg(feature = "net")]
    if world.contains_resource::<game_engine::net::ProjectionReplicaRole>() {
        return Err(LocalProjectionError::RoleNotAuthority(
            SimulationRole::ClientReplica,
        ));
    }
    Ok(())
}

/// 单机直通投影资源：供游戏/Godot 读取目录与批量采样，并提供权威控制方法。
///
/// 控制方法只改变投影授权与订阅，不写回模拟；采样结果已由 Rust 按目录方式
/// 解析完成，调用方/Godot 不得再次插值。客户端副本不能持有该资源。
#[derive(Resource)]
pub struct LocalProjection {
    projection: Projection,
    bridge: FieldBatchBridge,
    observer: ObserverId,
    last_sampled_tick: Option<u64>,
    last_error: Option<LocalProjectionError>,
    last_batch: Option<FieldBatch>,
    last_render_tick: Option<f64>,
    authority_allowed: bool,
    simulation_fault: Option<RuntimeFault>,
}

impl LocalProjection {
    /// 用默认采样配置为权威世界构造观察者直通投影。
    ///
    /// 构造会校验视图/定义/动态绑定与目标 `World` 一致；客户端副本、只读会话、
    /// 无效配置或绑定不一致都会拒绝。
    pub fn new(
        world: &mut World,
        compiled: &CompiledSimulation,
        dynamic: &DynamicWorld,
        observer: ObserverId,
    ) -> Result<Self, LocalProjectionError> {
        Self::with_config(
            world,
            compiled,
            dynamic,
            observer,
            FieldSampleConfig::default(),
        )
    }

    /// 用显式采样配置为权威世界构造观察者直通投影。
    pub fn with_config(
        world: &mut World,
        compiled: &CompiledSimulation,
        dynamic: &DynamicWorld,
        observer: ObserverId,
        config: FieldSampleConfig,
    ) -> Result<Self, LocalProjectionError> {
        authority_role(world)?;
        let mut projection = Projection::from_compiled(world, compiled, dynamic)?;
        let session = projection.connect(observer)?;
        let public = projection.refresh_public_catalog(observer)?;
        let mut bridge = FieldBatchBridge::with_config(observer, &public, config)?;
        bridge.establish_session(session);
        let frame = projection.refresh_observer(world, observer)?;
        bridge.apply_frame(&frame)?;
        projection.acknowledge(observer, frame.session, frame.sequence)?;
        Ok(Self {
            projection,
            bridge,
            observer,
            last_sampled_tick: None,
            last_error: None,
            last_batch: None,
            last_render_tick: None,
            authority_allowed: true,
            simulation_fault: None,
        })
    }

    /// 绑定的观察者。
    #[must_use]
    pub const fn observer(&self) -> ObserverId {
        self.observer
    }

    /// 当前投影会话；断线或失败关闭后为 `None`。
    #[must_use]
    pub fn session(&self) -> Option<SessionId> {
        self.bridge.state().session()
    }

    /// 当前授权短目录；失败关闭/断线时为空目录。
    #[must_use]
    pub fn catalog(&self) -> &FieldCatalog {
        self.bridge.catalog()
    }

    /// 当前公共目录版本；失败关闭/断线后为 `None`。
    #[must_use]
    pub fn public_catalog_version(&self) -> Option<CatalogVersion> {
        self.bridge.public_catalog_version()
    }

    /// 当前短目录版本。
    #[must_use]
    pub fn catalog_version(&self) -> FieldCatalogVersion {
        self.bridge.catalog_version()
    }

    /// 当前观察者投影状态（只读）。
    #[must_use]
    pub fn state(&self) -> &ProjectedState {
        self.bridge.state()
    }

    /// 当前字段桥只读引用。
    #[must_use]
    pub fn batch_bridge(&self) -> &FieldBatchBridge {
        &self.bridge
    }

    /// 当前底层授权投影器只读引用。
    #[must_use]
    pub fn projection(&self) -> &Projection {
        &self.projection
    }

    /// 当前生效的采样配置。
    #[must_use]
    pub fn config(&self) -> FieldSampleConfig {
        self.bridge.sampler().config()
    }

    /// 当前跟踪实体数。
    #[must_use]
    pub fn tracked_entity_count(&self) -> usize {
        self.bridge.tracked_entity_count()
    }

    /// 某实体字段保留的历史样本数。
    #[must_use]
    pub fn history_len(&self, entity: StableEntityId, field: FieldShortId) -> usize {
        self.bridge.history_len(entity, field)
    }

    /// 最近一次成功采样的权威固定步 tick。
    #[must_use]
    pub const fn last_sampled_tick(&self) -> Option<u64> {
        self.last_sampled_tick
    }

    /// 最近一次失败关闭的错误；恢复连接前保持存在。
    #[must_use]
    pub const fn last_error(&self) -> Option<&LocalProjectionError> {
        self.last_error.as_ref()
    }

    /// 已捕获的权威模拟故障；一旦存在即保持终端关闭，重连不能清除。
    #[must_use]
    pub const fn simulation_fault(&self) -> Option<&RuntimeFault> {
        self.simulation_fault.as_ref()
    }

    /// 最近一次显式 `sample_at` 或同步刷新得到的批量结果。
    #[must_use]
    pub const fn latest_batch(&self) -> Option<&FieldBatch> {
        self.last_batch.as_ref()
    }

    /// [`Self::latest_batch`] 的别名。
    #[must_use]
    pub const fn last_batch(&self) -> Option<&FieldBatch> {
        self.last_batch.as_ref()
    }

    /// 订阅一个稳定实体。
    pub fn subscribe(&mut self, entity: StableEntityId) -> bool {
        if !self.authority_ready() {
            return false;
        }
        let changed = self.projection.subscribe(self.observer, entity);
        if changed {
            self.invalidate_batch_cache();
        }
        changed
    }

    /// 取消订阅一个稳定实体。
    pub fn unsubscribe(&mut self, entity: StableEntityId) -> bool {
        if !self.authority_ready() {
            return false;
        }
        let changed = self.projection.unsubscribe(self.observer, entity);
        if changed {
            self.invalidate_batch_cache();
        }
        changed
    }

    /// 设置单一所有者；`None` 清除所有权。
    pub fn set_owner(&mut self, entity: StableEntityId, owner: Option<ObserverId>) -> bool {
        if !self.authority_ready() {
            return false;
        }
        let changed = self.projection.set_owner(entity, owner);
        if changed {
            self.invalidate_batch_cache();
        }
        changed
    }

    /// 将实体的单一所有者设为本地绑定的观察者。
    pub fn own(&mut self, entity: StableEntityId) -> bool {
        self.set_owner(entity, Some(self.observer))
    }

    /// 清除实体的所有权。
    pub fn disown(&mut self, entity: StableEntityId) -> bool {
        self.set_owner(entity, None)
    }

    /// 追加一名所有者授权；多所有者时受限字段默认收紧隐藏。
    pub fn grant_owner(&mut self, entity: StableEntityId, observer: ObserverId) -> bool {
        if !self.authority_ready() {
            return false;
        }
        let changed = self.projection.grant_owner(entity, observer);
        if changed {
            self.invalidate_batch_cache();
        }
        changed
    }

    /// 撤销一名所有者授权。
    pub fn revoke_owner(&mut self, entity: StableEntityId, observer: ObserverId) -> bool {
        if !self.authority_ready() {
            return false;
        }
        let changed = self.projection.revoke_owner(entity, observer);
        if changed {
            self.invalidate_batch_cache();
        }
        changed
    }

    /// 模拟断线：立即清空会话、授权目录、桥状态与历史。
    ///
    /// 断线后保持离线，直到宿主显式调用 [`Self::connect`] 并重新订阅/授权。
    pub fn disconnect(&mut self) {
        self.projection.disconnect(self.observer);
        self.bridge.disconnect();
        self.last_sampled_tick = None;
        self.invalidate_batch_cache();
        if self.authority_allowed && self.simulation_fault.is_none() {
            self.last_error = None;
        }
    }

    /// 建立/重连观察者会话并清空旧历史。
    ///
    /// 仅在非失败关闭的权威资源上可用；重连不会继承旧订阅或所有权，且不能
    /// 绕过已记录的权威模拟故障。
    pub fn connect(&mut self) -> Result<SessionId, LocalProjectionError> {
        if let Some(fault) = &self.simulation_fault {
            let error = LocalProjectionError::SimulationFault(fault.clone());
            self.last_error = Some(error.clone());
            return Err(error);
        }
        if !self.authority_allowed {
            return Err(self
                .last_error
                .clone()
                .unwrap_or(LocalProjectionError::RoleNotAuthority(
                    SimulationRole::ClientReplica,
                )));
        }
        if let Some(session) = self.bridge.state().session() {
            return Ok(session);
        }
        let session = match self.projection.connect(self.observer) {
            Ok(session) => session,
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
        };
        self.bridge.establish_session(session);
        self.last_sampled_tick = None;
        self.last_error = None;
        self.invalidate_batch_cache();
        Ok(session)
    }

    /// 立即同步目录/投影帧并清理失效历史，不追加新的固定步样本。
    ///
    /// 正常宿主由 `PostUpdate` 自动调用；手动调用可用于需要马上反映控制变更的
    /// 诊断或非 Bevy 驱动场景。
    pub fn refresh(&mut self, world: &World) -> Result<(), LocalProjectionError> {
        match self.gate_ready(world)? {
            RuntimeGate::InStep => Ok(()),
            RuntimeGate::Ready(_) => self.sync_world(world, true),
        }
    }

    /// 在当前渲染时刻批量采样已解析的授权字段值。
    ///
    /// 采样前由字段桥同步清理失效历史；结果可直接交给 Godot，无需也不得二次
    /// 插值或写回模拟。失败时失败关闭并返回错误。
    pub fn sample_at(&mut self, render_tick: f64) -> Result<FieldBatch, LocalProjectionError> {
        if let Some(error) = &self.last_error {
            return Err(error.clone());
        }
        let batch = match self.bridge.sample_at(render_tick) {
            Ok(batch) => batch,
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
        };
        self.last_render_tick = Some(render_tick);
        self.last_batch = Some(batch.clone());
        Ok(batch)
    }

    fn authority_ready(&self) -> bool {
        self.authority_allowed && self.last_error.is_none()
    }

    fn invalidate_batch_cache(&mut self) {
        self.last_batch = None;
        self.last_render_tick = None;
    }

    fn fail_closed(&mut self, error: LocalProjectionError) {
        self.projection.disconnect(self.observer);
        self.bridge.disconnect();
        self.last_sampled_tick = None;
        self.invalidate_batch_cache();
        self.last_error = Some(error);
    }

    fn fail_for_simulation_fault(&mut self, fault: RuntimeFault) {
        let fault = match &self.simulation_fault {
            Some(existing) => existing.clone(),
            None => {
                self.simulation_fault = Some(fault.clone());
                fault
            }
        };
        self.fail_closed(LocalProjectionError::SimulationFault(fault));
    }

    fn gate_ready(&mut self, world: &World) -> Result<RuntimeGate, LocalProjectionError> {
        match runtime_gate(world) {
            Ok(gate) => Ok(gate),
            Err(fault) => {
                let error = LocalProjectionError::SimulationFault(fault.clone());
                self.fail_for_simulation_fault(fault);
                Err(error)
            }
        }
    }

    fn disable_for_role(&mut self, error: LocalProjectionError) {
        self.authority_allowed = false;
        self.fail_closed(error);
    }

    fn sync_world(&mut self, world: &World, reconcile: bool) -> Result<(), LocalProjectionError> {
        if !self.authority_allowed {
            return Err(self
                .last_error
                .clone()
                .unwrap_or(LocalProjectionError::RoleNotAuthority(
                    SimulationRole::ClientReplica,
                )));
        }
        if let Some(error) = &self.last_error {
            return Err(error.clone());
        }
        if self.bridge.state().session().is_none() {
            if let Err(error) = self.bridge.reconcile() {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
            self.refresh_cached_batch()?;
            return Ok(());
        }

        let public = match self.projection.refresh_public_catalog(self.observer) {
            Ok(public) => public,
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
        };
        if let Err(error) = self.bridge.apply_public_catalog(&public) {
            let error = LocalProjectionError::from(error);
            self.fail_closed(error.clone());
            return Err(error);
        }
        let frame = match self.projection.refresh_observer(world, self.observer) {
            Ok(frame) => frame,
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
        };
        if let Err(error) = self.bridge.apply_frame(&frame) {
            let error = LocalProjectionError::from(error);
            self.fail_closed(error.clone());
            return Err(error);
        }
        // 直通路径没有远端 ACK：本地帧成功落入字段桥后立即确认，及时回收
        // Projection 中已确认的撤权/移除墓碑，避免反复进出时无界积累。
        if let Err(error) =
            self.projection
                .acknowledge(self.observer, frame.session, frame.sequence)
        {
            let error = LocalProjectionError::from(error);
            self.fail_closed(error.clone());
            return Err(error);
        }
        if reconcile {
            if let Err(error) = self.bridge.reconcile() {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                return Err(error);
            }
            self.refresh_cached_batch()?;
        }
        Ok(())
    }

    fn refresh_cached_batch(&mut self) -> Result<(), LocalProjectionError> {
        let (Some(render_tick), Some(_)) = (self.last_render_tick, self.last_batch.as_ref()) else {
            return Ok(());
        };
        // `FieldBatchBridge::sample_at` 只读解析当前历史：已过期字段会按当前
        // 代次/保留窗口重新报告，不会被“消费”掉。这里仅刷新缓存，让尚未交给
        // Godot 的过期字段继续出现在 `latest_batch` 中，直到其被采样或历史失效。
        match self.bridge.sample_at(render_tick) {
            Ok(batch) => {
                self.last_batch = Some(batch);
                Ok(())
            }
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                Err(error)
            }
        }
    }

    fn fixed_post_update(&mut self, world: &World) -> Result<(), LocalProjectionError> {
        let tick = match self.gate_ready(world)? {
            RuntimeGate::InStep => return Ok(()),
            RuntimeGate::Ready(tick) => tick,
        };
        let Some(tick) = tick else {
            // 没有权威 SimulationState 时绝不臆造 tick，只做无历史追加的同步清理。
            return self.sync_world(world, true);
        };
        self.sync_world(world, false)?;
        if self.last_sampled_tick == Some(tick) {
            return Ok(());
        }
        match self.bridge.sample_tick(tick) {
            Ok(()) => {
                self.last_sampled_tick = Some(tick);
                self.refresh_cached_batch()?;
                Ok(())
            }
            Err(error) => {
                let error = LocalProjectionError::from(error);
                self.fail_closed(error.clone());
                Err(error)
            }
        }
    }

    fn post_update(&mut self, world: &World) -> Result<(), LocalProjectionError> {
        match self.gate_ready(world)? {
            RuntimeGate::InStep => Ok(()),
            RuntimeGate::Ready(_) => self.sync_world(world, true),
        }
    }
}

/// 显式可选单机直通 Bevy 插件。
///
/// 宿主必须主动安装并传入经验证的 [`CompiledSimulation`]、绑定到目标 `World`
/// 的 [`DynamicWorld`] 与本地观察者。副本/只读角色、重复安装或无效绑定都会被
/// 拒绝，不会被默认表现插件自动启用。
pub struct LocalProjectionPlugin {
    compiled: CompiledSimulation,
    dynamic: DynamicWorld,
    observer: ObserverId,
    config: FieldSampleConfig,
}

impl LocalProjectionPlugin {
    /// 使用默认采样配置创建单机直通插件。
    pub fn new(compiled: CompiledSimulation, dynamic: DynamicWorld, observer: ObserverId) -> Self {
        Self::with_config(compiled, dynamic, observer, FieldSampleConfig::default())
    }

    /// 使用显式采样配置创建单机直通插件。
    pub fn with_config(
        compiled: CompiledSimulation,
        dynamic: DynamicWorld,
        observer: ObserverId,
        config: FieldSampleConfig,
    ) -> Self {
        Self {
            compiled,
            dynamic,
            observer,
            config,
        }
    }
}

impl Plugin for LocalProjectionPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            !app.world().contains_resource::<LocalProjection>(),
            "单机直通投影只能安装一次"
        );
        let local = LocalProjection::with_config(
            app.world_mut(),
            &self.compiled,
            &self.dynamic,
            self.observer,
            self.config,
        )
        .expect(
            "LocalProjectionPlugin 需要单机/服务端权威角色、已绑定且与定义/视图一致的 World、有效观察者与采样配置",
        );
        app.insert_resource(local)
            .add_systems(First, local_projection_guard_authority)
            .add_systems(PreUpdate, local_projection_guard_authority)
            .add_systems(FixedPreUpdate, local_projection_guard_authority)
            .add_systems(FixedPostUpdate, local_projection_fixed_post_update)
            .add_systems(
                PostUpdate,
                (
                    local_projection_guard_authority,
                    local_projection_post_update,
                )
                    .chain(),
            );
    }
}

fn local_projection_guard_authority(world: &mut World) {
    if let Err(error) = authority_role(world) {
        if let Some(mut local) = world.get_resource_mut::<LocalProjection>() {
            local.disable_for_role(error);
        }
        return;
    }
    if let Some(fault) = world
        .get_resource::<SimulationState>()
        .and_then(|state| state.fault().cloned())
    {
        if let Some(mut local) = world.get_resource_mut::<LocalProjection>() {
            local.fail_for_simulation_fault(fault);
        }
    }
}

fn local_projection_fixed_post_update(world: &mut World) {
    world.resource_scope(|world, mut local: Mut<LocalProjection>| {
        let _ = local.fixed_post_update(&*world);
    });
}

fn local_projection_post_update(world: &mut World) {
    world.resource_scope(|world, mut local: Mut<LocalProjection>| {
        let _ = local.post_update(&*world);
    });
}

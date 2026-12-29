//! 显式可选的远端投影表现接入。
//!
//! 本模块把 `game_engine::net::ProjectionClient` 与逐帧
//! [`ProjectionSample`] 接到表现字段桥与采样历史：
//!
//! - 只有宿主显式安装 [`RemoteProjectionPlugin`] 才会启用，默认表现插件不会
//!   自动安装；插件要求 [`ProjectionClient`] 已由 `ProjectionClientPlugin` 建立；
//! - 同一渲染帧收到多条样本时，按服务器 tick 升序推进历史；重复 tick 只刷新
//!   授权目录/投影状态并清理失效字段，不重复追加或改写历史；
//! - 即使本帧没有样本，也会同步客户端断线、目录变化与投影状态变化并立即清空
//!   失效历史；会话严格单调，断线或重连后旧会话样本不得重入；
//! - 对外只暴露观察者授权短目录与批量采样结果，复用既有
//!   [`FieldBatch`] 数据结构，不改变 Godot 侧的机械转换契约；
//! - 服务器时间以最新样本 tick 加本地经过的固定步估算，渲染时刻再减去缓冲
//!   延迟并受最新已收样本 tick 上界约束，永不在最新样本之后外推；
//! - 任一目录/状态/采样错误都会失败关闭：清空桥、目录与历史并保持关闭，直到
//!   新会话样本重新建立基线，旧会话不会因失败关闭而重新进入。

use std::time::Duration;

use bevy::prelude::*;
use game_engine::net::{ProjectionClient, ProjectionSample};
use game_engine::presentation::field_samples::{
    FieldCatalog, FieldCatalogVersion, FieldSampleConfig, FieldSampleError,
};
use game_engine::presentation::interp::monotonic_now_ms;
use game_engine::projection::{
    CatalogVersion, ObserverId, ProjectedState, PublicFieldCatalog, SessionId,
};

use crate::presentation::field_bridge::{FieldBatch, FieldBatchBridge, FieldBridgeError};

/// 默认的服务器时间插值缓冲延迟（固定步数）。
pub const DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS: u64 = 2;
/// 服务器时间插值延迟的硬上界（固定步数）。
///
/// 超过采样最大有效时间跨度的延迟只会让全部字段过期，因此以上限钳制配置。
pub const MAX_SERVER_INTERPOLATION_DELAY_TICKS: u64 =
    game_engine::presentation::field_samples::DEFAULT_MAX_SAMPLE_AGE_TICKS;

/// 远端投影每帧同步系统集合；发布层可用它约束运行顺序。
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RemoteProjectionSync;

/// 远端投影装配/运行/采样错误；运行期错误会触发失败关闭。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteProjectionError {
    /// 字段桥目录、状态或采样错误。
    Bridge(FieldBridgeError),
    /// 采样配置非法。
    InvalidConfig(FieldSampleError),
    /// 固定步长为零，无法换算服务器时间。
    InvalidFixedStep,
    /// 样本观察者与当前绑定观察者不一致。
    ObserverMismatch {
        /// 当前绑定观察者。
        expected: ObserverId,
        /// 样本观察者。
        actual: ObserverId,
    },
    /// 样本会话与当前活跃会话不一致。
    SessionMismatch {
        /// 当前活跃会话。
        expected: SessionId,
        /// 样本携带的会话（可能尚未握手）。
        actual: Option<SessionId>,
    },
    /// 拒绝旧会话重入。
    StaleSession {
        /// 传入的旧会话。
        incoming: SessionId,
        /// 已见过的最高会话。
        highest: SessionId,
    },
    /// 尚无可用观察者，无法构造批量结果。
    NotConnected,
}

impl std::fmt::Display for RemoteProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bridge(error) => write!(f, "远端字段桥错误：{error}"),
            Self::InvalidConfig(error) => write!(f, "远端采样配置错误：{error}"),
            Self::InvalidFixedStep => write!(f, "远端投影固定步长不能为 0"),
            Self::ObserverMismatch { expected, actual } => write!(
                f,
                "远端投影样本观察者 {actual} 与当前观察者 {expected} 不一致"
            ),
            Self::SessionMismatch { expected, actual } => {
                write!(
                    f,
                    "远端投影样本会话 {actual:?} 与当前会话 {expected} 不一致"
                )
            }
            Self::StaleSession { incoming, highest } => {
                write!(f, "拒绝旧远端投影会话 {incoming}（已见最高会话 {highest}）")
            }
            Self::NotConnected => write!(f, "远端投影尚未绑定观察者"),
        }
    }
}

impl std::error::Error for RemoteProjectionError {}

impl From<FieldBridgeError> for RemoteProjectionError {
    fn from(error: FieldBridgeError) -> Self {
        Self::Bridge(error)
    }
}

struct IncomingSample {
    tick: u64,
    state: ProjectedState,
    catalog: PublicFieldCatalog,
}

/// 远端投影表现资源：只公开授权短目录、批量采样与服务器时间边界。
#[derive(Resource)]
pub struct RemoteProjection {
    observer: Option<ObserverId>,
    active_session: Option<SessionId>,
    highest_session: Option<SessionId>,
    bridge: Option<FieldBatchBridge>,
    last_sampled_tick: Option<u64>,
    latest_received_tick: Option<u64>,
    latest_received_at_ms: Option<u64>,
    sample_config: FieldSampleConfig,
    fixed_step: Duration,
    interpolation_delay_ticks: u64,
    empty_catalog: FieldCatalog,
    last_error: Option<RemoteProjectionError>,
    last_batch: Option<FieldBatch>,
    last_render_tick: Option<f64>,
}

impl RemoteProjection {
    /// 构造远端投影资源；通常由 [`RemoteProjectionPlugin`] 完成。
    pub fn new(
        sample_config: FieldSampleConfig,
        interpolation_delay_ticks: u64,
        fixed_step: Duration,
    ) -> Result<Self, RemoteProjectionError> {
        if sample_config.history_capacity == 0 {
            return Err(RemoteProjectionError::InvalidConfig(
                FieldSampleError::InvalidConfig {
                    field: "history_capacity",
                },
            ));
        }
        if sample_config.max_tracked_entities == 0 {
            return Err(RemoteProjectionError::InvalidConfig(
                FieldSampleError::InvalidConfig {
                    field: "max_tracked_entities",
                },
            ));
        }
        if sample_config.max_sample_age_ticks == 0 {
            return Err(RemoteProjectionError::InvalidConfig(
                FieldSampleError::InvalidConfig {
                    field: "max_sample_age_ticks",
                },
            ));
        }
        if fixed_step.is_zero() {
            return Err(RemoteProjectionError::InvalidFixedStep);
        }
        Ok(Self {
            observer: None,
            active_session: None,
            highest_session: None,
            bridge: None,
            last_sampled_tick: None,
            latest_received_tick: None,
            latest_received_at_ms: None,
            sample_config,
            fixed_step,
            interpolation_delay_ticks: interpolation_delay_ticks
                .min(MAX_SERVER_INTERPOLATION_DELAY_TICKS),
            empty_catalog: FieldCatalog::empty(),
            last_error: None,
            last_batch: None,
            last_render_tick: None,
        })
    }

    /// 当前授权的短字段目录；断线或失败关闭时为空目录。
    #[must_use]
    pub fn catalog(&self) -> &FieldCatalog {
        self.bridge
            .as_ref()
            .map_or(&self.empty_catalog, FieldBatchBridge::catalog)
    }

    /// 当前授权短目录版本。
    #[must_use]
    pub fn catalog_version(&self) -> FieldCatalogVersion {
        self.bridge.as_ref().map_or_else(
            || self.empty_catalog.version(),
            FieldBatchBridge::catalog_version,
        )
    }

    /// 当前逐连接公共目录版本；断线或失败关闭后为 `None`。
    #[must_use]
    pub fn public_catalog_version(&self) -> Option<CatalogVersion> {
        self.bridge
            .as_ref()
            .and_then(FieldBatchBridge::public_catalog_version)
    }

    /// 最近一次按服务器 tick 推进到的采样 tick。
    #[must_use]
    pub const fn last_sampled_tick(&self) -> Option<u64> {
        self.last_sampled_tick
    }

    /// 最近一次失败关闭的错误；新会话重建前保持存在。
    #[must_use]
    pub const fn last_error(&self) -> Option<&RemoteProjectionError> {
        self.last_error.as_ref()
    }

    /// 最近一次成功批量采样的结果。
    #[must_use]
    pub const fn latest_batch(&self) -> Option<&FieldBatch> {
        self.last_batch.as_ref()
    }

    /// [`Self::latest_batch`] 的别名。
    #[must_use]
    pub const fn last_batch(&self) -> Option<&FieldBatch> {
        self.last_batch.as_ref()
    }

    /// 生效的服务器时间插值延迟（固定步数，已按上界钳制）。
    #[must_use]
    pub const fn interpolation_delay_ticks(&self) -> u64 {
        self.interpolation_delay_ticks
    }

    /// 服务器时间插值延迟的硬上界（固定步数）。
    #[must_use]
    pub const fn max_interpolation_delay_ticks(&self) -> u64 {
        MAX_SERVER_INTERPOLATION_DELAY_TICKS
    }

    /// 最新已收样本 tick，也是服务器时间插值渲染时刻的上界（绝不外推）。
    #[must_use]
    pub const fn interpolation_upper_bound_tick(&self) -> Option<u64> {
        self.latest_received_tick
    }

    /// 按本地单调毫秒估算当前服务器时间（固定步浮点坐标）。
    #[must_use]
    pub fn server_time_tick(&self, now_ms: u64) -> Option<f64> {
        let latest = self.latest_received_tick?;
        let received = self.latest_received_at_ms?;
        let step_ms = self.fixed_step.as_secs_f64() * 1_000.0;
        if step_ms <= 0.0 || !step_ms.is_finite() {
            return Some(latest as f64);
        }
        let elapsed = now_ms.saturating_sub(received) as f64 / step_ms;
        Some(latest as f64 + elapsed)
    }

    /// 在当前渲染时刻批量采样：服务器时间估算减延迟，并夹到已收样本上界内。
    pub fn sample_now(&mut self) -> Result<FieldBatch, RemoteProjectionError> {
        let now_ms = monotonic_now_ms();
        match self.server_time_tick(now_ms) {
            Some(server_time) => self.sample_at_server_time(server_time),
            None => self.sample_at(0.0),
        }
    }

    /// 用估算的服务器时间坐标（固定步单位）批量采样。
    ///
    /// 渲染用时刻为 `server_time_tick - interpolation_delay_ticks`，且不会超过
    /// 最新已收样本 tick；结果已由 Rust 解析，调用方不得二次插值。
    pub fn sample_at_server_time(
        &mut self,
        server_time_tick: f64,
    ) -> Result<FieldBatch, RemoteProjectionError> {
        if !server_time_tick.is_finite() {
            return Err(Self::invalid_render_tick());
        }
        let delayed = server_time_tick - self.interpolation_delay_ticks as f64;
        let render_tick = self
            .latest_received_tick
            .map_or(delayed, |upper| delayed.min(upper as f64));
        self.sample_at(render_tick)
    }

    /// 在给定渲染固定步坐标批量采样授权字段值。
    ///
    /// 调用前会同步清理撤权/代次/断线状态；采样只读，不写回投影或模拟。
    pub fn sample_at(&mut self, render_tick: f64) -> Result<FieldBatch, RemoteProjectionError> {
        if let Some(error) = &self.last_error {
            return Err(error.clone());
        }
        let batch = match self.sample_uncached(render_tick) {
            Ok(batch) => batch,
            Err(error) => {
                self.fail_closed(error.clone());
                return Err(error);
            }
        };
        self.last_render_tick = Some(render_tick);
        self.last_batch = Some(batch.clone());
        Ok(batch)
    }

    fn invalid_render_tick() -> RemoteProjectionError {
        RemoteProjectionError::Bridge(FieldBridgeError::Sample(
            FieldSampleError::InvalidRenderTick,
        ))
    }

    fn sample_uncached(&mut self, render_tick: f64) -> Result<FieldBatch, RemoteProjectionError> {
        if !render_tick.is_finite() {
            return Err(Self::invalid_render_tick());
        }
        let bridge = self
            .bridge
            .as_mut()
            .ok_or(RemoteProjectionError::NotConnected)?;
        bridge
            .sample_at(render_tick)
            .map_err(RemoteProjectionError::Bridge)
    }

    fn sync_frame(
        &mut self,
        client: Option<&ProjectionClient>,
        incoming: Vec<IncomingSample>,
        now_ms: u64,
    ) -> Result<(), RemoteProjectionError> {
        let Some(client) = client else {
            self.clear_disconnected();
            return Ok(());
        };
        let (Some(observer), Some(client_state), Some(client_catalog)) =
            (client.observer(), client.state(), client.catalog())
        else {
            self.clear_disconnected();
            return Ok(());
        };
        let Some(session) = client_state.session() else {
            self.clear_disconnected();
            return Ok(());
        };
        if let Err(error) = self.ensure_active(observer, session, client_state, client_catalog) {
            self.fail_closed(error.clone());
            return Err(error);
        }

        let mut accepted = Vec::new();
        for sample in incoming {
            // 旧会话或其他会话样本不得重入；会话匹配后再校验观察者。
            if sample.state.session() != Some(session) {
                continue;
            }
            if sample.state.observer() != observer {
                let error = RemoteProjectionError::ObserverMismatch {
                    expected: observer,
                    actual: sample.state.observer(),
                };
                self.fail_closed(error.clone());
                return Err(error);
            }
            accepted.push(sample);
        }
        accepted.sort_by_key(|sample| sample.tick);

        for sample in &accepted {
            if self
                .last_sampled_tick
                .is_some_and(|last| sample.tick < last)
            {
                continue;
            }
            let duplicate = self.last_sampled_tick == Some(sample.tick);
            if let Err(error) = self.process_sample(sample, duplicate, now_ms) {
                self.fail_closed(error.clone());
                return Err(error);
            }
        }

        if let Err(error) = self.sync_client_changes(client_state, client_catalog) {
            self.fail_closed(error.clone());
            return Err(error);
        }
        if let Err(error) = self.refresh_cached_batch() {
            self.fail_closed(error.clone());
            return Err(error);
        }
        Ok(())
    }

    fn ensure_active(
        &mut self,
        observer: ObserverId,
        session: SessionId,
        state: &ProjectedState,
        catalog: &PublicFieldCatalog,
    ) -> Result<(), RemoteProjectionError> {
        if self.bridge.is_some()
            && self.active_session == Some(session)
            && self.observer == Some(observer)
        {
            return Ok(());
        }
        if let Some(active) = self.active_session {
            if active != session {
                if let Some(highest) = self.highest_session {
                    if session <= highest {
                        return Err(RemoteProjectionError::StaleSession {
                            incoming: session,
                            highest,
                        });
                    }
                }
                self.clear_active();
            } else if let Some(expected) = self.observer {
                if expected != observer {
                    return Err(RemoteProjectionError::ObserverMismatch {
                        expected,
                        actual: observer,
                    });
                }
            } else {
                self.clear_active();
            }
        } else if let Some(highest) = self.highest_session {
            if session <= highest {
                return Err(RemoteProjectionError::StaleSession {
                    incoming: session,
                    highest,
                });
            }
        }

        let mut bridge = FieldBatchBridge::with_config(observer, catalog, self.sample_config)?;
        bridge.establish_session(session);
        bridge.replace_state(state.clone())?;

        self.observer = Some(observer);
        self.active_session = Some(session);
        self.highest_session = Some(
            self.highest_session
                .map_or(session, |highest| highest.max(session)),
        );
        self.bridge = Some(bridge);
        self.last_sampled_tick = None;
        self.latest_received_tick = None;
        self.latest_received_at_ms = None;
        self.last_error = None;
        self.last_batch = None;
        self.last_render_tick = None;
        Ok(())
    }

    fn process_sample(
        &mut self,
        sample: &IncomingSample,
        duplicate: bool,
        now_ms: u64,
    ) -> Result<(), RemoteProjectionError> {
        let observer = self.observer.ok_or(RemoteProjectionError::NotConnected)?;
        let session = self
            .active_session
            .ok_or(RemoteProjectionError::NotConnected)?;
        if sample.state.observer() != observer {
            return Err(RemoteProjectionError::ObserverMismatch {
                expected: observer,
                actual: sample.state.observer(),
            });
        }
        if sample.state.session() != Some(session) {
            return Err(RemoteProjectionError::SessionMismatch {
                expected: session,
                actual: sample.state.session(),
            });
        }
        let bridge = self
            .bridge
            .as_mut()
            .ok_or(RemoteProjectionError::NotConnected)?;
        bridge.apply_public_catalog(&sample.catalog)?;
        bridge.update_state(sample.state.clone())?;
        if duplicate {
            // 重复 tick 只刷新授权/代次清理，不改写该 tick 已记录的历史值。
            bridge.reconcile()?;
        } else {
            bridge.sample_tick(sample.tick)?;
            self.last_sampled_tick = Some(sample.tick);
        }
        self.latest_received_tick = Some(sample.tick);
        self.latest_received_at_ms = Some(now_ms);
        Ok(())
    }

    fn sync_client_changes(
        &mut self,
        state: &ProjectedState,
        catalog: &PublicFieldCatalog,
    ) -> Result<(), RemoteProjectionError> {
        let observer = self.observer.ok_or(RemoteProjectionError::NotConnected)?;
        let session = self
            .active_session
            .ok_or(RemoteProjectionError::NotConnected)?;
        if state.observer() != observer {
            return Err(RemoteProjectionError::ObserverMismatch {
                expected: observer,
                actual: state.observer(),
            });
        }
        if state.session() != Some(session) {
            return Err(RemoteProjectionError::SessionMismatch {
                expected: session,
                actual: state.session(),
            });
        }
        let bridge = self
            .bridge
            .as_mut()
            .ok_or(RemoteProjectionError::NotConnected)?;
        // 直接比较实际桥状态/目录与最终客户端，避免缓存掩盖较早样本留下的旧授权。
        let catalog_changed = bridge.apply_public_catalog(catalog)?;
        let state_changed = bridge.state() != state;
        if state_changed {
            bridge.update_state(state.clone())?;
        }
        if catalog_changed {
            self.last_batch = None;
            self.last_render_tick = None;
        }
        Ok(())
    }

    fn refresh_cached_batch(&mut self) -> Result<(), RemoteProjectionError> {
        let Some(render_tick) = self.last_render_tick else {
            return Ok(());
        };
        if self.last_batch.is_none() {
            return Ok(());
        }
        let batch = self.sample_uncached(render_tick)?;
        self.last_batch = Some(batch);
        Ok(())
    }

    fn clear_active(&mut self) {
        self.observer = None;
        self.bridge = None;
        self.active_session = None;
        self.last_sampled_tick = None;
        self.latest_received_tick = None;
        self.latest_received_at_ms = None;
        self.last_batch = None;
        self.last_render_tick = None;
    }

    fn clear_disconnected(&mut self) {
        self.clear_active();
        self.last_error = None;
    }

    fn fail_closed(&mut self, error: RemoteProjectionError) {
        self.clear_active();
        self.last_error = Some(error);
    }
}

/// 显式可选的远端投影 Bevy 插件。
///
/// 宿主必须在安装 `ProjectionClientPlugin` 之后主动安装本插件；默认表现管线
/// 不会自动启用，也不会修改任何传输或既有 Godot 桥接口。
pub struct RemoteProjectionPlugin {
    sample_config: FieldSampleConfig,
    interpolation_delay_ticks: u64,
}

impl Default for RemoteProjectionPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteProjectionPlugin {
    /// 使用默认采样配置与默认服务器时间插值延迟创建插件。
    #[must_use]
    pub fn new() -> Self {
        Self {
            sample_config: FieldSampleConfig::default(),
            interpolation_delay_ticks: DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS,
        }
    }

    /// 使用显式采样配置与服务器时间插值延迟（固定步数）创建插件。
    #[must_use]
    pub fn with_config(sample_config: FieldSampleConfig, interpolation_delay_ticks: u64) -> Self {
        Self {
            sample_config,
            interpolation_delay_ticks,
        }
    }
}

impl Plugin for RemoteProjectionPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            !app.world().contains_resource::<RemoteProjection>(),
            "远端投影插件只能安装一次"
        );
        assert!(
            app.world().contains_resource::<ProjectionClient>(),
            "RemoteProjectionPlugin 必须在 ProjectionClientPlugin 之后安装"
        );
        let fixed_step = app
            .world()
            .get_resource::<Time<Fixed>>()
            .map(Time::<Fixed>::timestep)
            .expect("RemoteProjectionPlugin 需要 Time<Fixed> 固定步时钟");
        let projection = RemoteProjection::new(
            self.sample_config,
            self.interpolation_delay_ticks,
            fixed_step,
        )
        .expect("RemoteProjectionPlugin 需要有效采样配置与非零固定步长");
        app.add_message::<ProjectionSample>()
            .insert_resource(projection)
            .configure_sets(PostUpdate, RemoteProjectionSync)
            .add_systems(
                PostUpdate,
                sync_remote_projection.in_set(RemoteProjectionSync),
            );
    }
}

fn sync_remote_projection(
    client: Option<Res<ProjectionClient>>,
    mut samples: MessageReader<ProjectionSample>,
    mut projection: ResMut<RemoteProjection>,
) {
    let incoming = samples
        .read()
        .map(|sample| IncomingSample {
            tick: sample.tick,
            state: sample.state.clone(),
            catalog: sample.catalog.clone(),
        })
        .collect();
    let _ = projection.sync_frame(client.as_deref(), incoming, monotonic_now_ms());
}

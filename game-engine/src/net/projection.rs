//! 观察者投影的 Replicon 适配。
//!
//! 本模块把 [`crate::projection`] 中有界的逐连接字节协议接入 bevy_replicon 0.43
//! 的逐连接有序可靠消息，不改变现有原生复制路径：
//! - 只有服务器端带 [`AuthorizedClient`] 的连接才被绑定到独立 [`ObserverId`]；
//!   绑定、订阅和所有权都由服务器侧资源决定，客户端消息不携带这些权威信息；
//! - 服务器先经有序可靠通道仅向该连接发送其分配的观察者+会话绑定，再发送公共
//!   字段目录握手与数据帧；客户端不接受未绑定的目录/数据，也不接受会话中途替换
//!   或跨观察者/旧会话消息；
//! - 服务器先发送公共字段目录握手，再发送该目录版本下的数据帧（撤权时目录先于
//!   帧更新，且旧目录版本帧不会被发出）；
//! - 客户端只回 ACK / 重同步请求，服务器按消息来源连接归属，只影响该连接自身；
//! - 每连接未确认帧积压有界；编码、应用、积压或协议错误会丢弃旧积压并触发
//!   显式全量重同步，重同步帧清除客户端帧外旧状态；
//! - 断线/失去授权时清理服务端观察者和客户端接收状态；
//! - Replicon 协议哈希显式绑定投影线协议版本、预算和精确固定步长，并要求
//!   `AuthMethod::ProtocolCheck`。副本不能安装服务器权威插件。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use bevy::prelude::*;
use bevy_replicon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::definition::CompiledSimulation;
use crate::dynamic::DynamicWorld;
use crate::identity::StableEntityId;
use crate::projection::{
    CatalogVersion, DeliveryStatus, FrameSequence, ObserverId, ProjectedState, Projection,
    PublicFieldCatalog, SessionId, WireChunkReceive, WireError, WireReceiver, MAX_WIRE_BYTES,
    WIRE_PROTOCOL_VERSION,
};
use crate::simulation::SimulationState;

/// 投影线协议在 Replicon 协议哈希中的固定身份名。
pub const PROJECTION_PROTOCOL_NAME: &str = "voxeldustry-projection-wire-v1";

/// 逐连接投影网络预算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectionNetConfig {
    /// 单条目录/帧消息字节上限；超过 [`MAX_WIRE_BYTES`] 时按协议上限封顶。
    pub max_wire_bytes: usize,
    /// 单连接尚未确认的帧数量上限。
    pub max_pending_frames: usize,
    /// 单连接尚未确认的帧字节数上限。
    pub max_pending_bytes: usize,
}

impl Default for ProjectionNetConfig {
    fn default() -> Self {
        Self {
            max_wire_bytes: MAX_WIRE_BYTES,
            max_pending_frames: 32,
            max_pending_bytes: MAX_WIRE_BYTES.saturating_mul(4),
        }
    }
}

impl ProjectionNetConfig {
    fn normalized(self) -> Self {
        let max_wire_bytes = self.max_wire_bytes.clamp(1, MAX_WIRE_BYTES);
        let max_pending_frames = self.max_pending_frames.max(1);
        let max_pending_bytes = self.max_pending_bytes.max(max_wire_bytes);
        Self {
            max_wire_bytes,
            max_pending_frames,
            max_pending_bytes,
        }
    }
}

/// 投影协议身份：线协议版本、精确固定步长与单消息线预算。
///
/// 两端以完全相同的内容写入 [`ProtocolHasher`]；任一项不同都会让默认
/// `ProtocolCheck` 拒绝授权。未确认积压上限是本地传输/内存策略，不进入线协议身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProjectionProtocolIdentity {
    pub name: &'static str,
    pub wire_version: u16,
    pub fixed_step_secs: u64,
    pub fixed_step_nanos: u32,
    pub max_wire_bytes: u64,
}

impl ProjectionProtocolIdentity {
    fn new(fixed_step: Duration, config: ProjectionNetConfig) -> Self {
        Self {
            name: PROJECTION_PROTOCOL_NAME,
            wire_version: WIRE_PROTOCOL_VERSION,
            fixed_step_secs: fixed_step.as_secs(),
            fixed_step_nanos: fixed_step.subsec_nanos(),
            max_wire_bytes: config.max_wire_bytes as u64,
        }
    }
}

#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectionFixedStep(Duration);

#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectionProtocolRegistration(ProjectionProtocolIdentity);

/// 无 `SimulationState` 时的服务器固定步计数（仅在固定步推进，撤权刷新不递增）。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProjectionFixedStepCount(u64);

fn authoritative_projection_tick(world: &World) -> u64 {
    world
        .get_resource::<SimulationState>()
        .map(SimulationState::tick)
        .unwrap_or_else(|| {
            world
                .get_resource::<ProjectionFixedStepCount>()
                .map_or(0, |count| count.0)
        })
}

/// 服务器到客户端的投影消息；同一有序可靠通道依次承载连接绑定、目录握手与数据帧。
///
/// [`Self::Bind`] 只由服务器在 Replicon 验证连接授权后，通过
/// `SendTargets::Single` 发给对应连接；客户端不参与猜测或指定观察者/会话。
#[derive(Message, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectionDownstream {
    /// 服务器为该连接分配的观察者与会话绑定；必须先于任何字节消息到达。
    Bind {
        /// 服务器分配的观察者裸值（非 0）。
        observer: u64,
        /// 服务器分配的会话裸值（非 0）。
        session: u64,
    },
    /// [`Projection::encode_handshake`] 或 [`Projection::encode_frame_chunks`] 的单个分片/单包。
    Bytes {
        /// 该帧携带的权威模拟 tick（无 `SimulationState` 时为固定步计数，撤权刷新不推进）。
        tick: u64,
        /// 目录握手或数据帧字节。
        bytes: Vec<u8>,
    },
}

/// 单个渲染帧内最多保留并向上游发出的完整 [`ProjectionSample`] 数量。
pub const MAX_PROJECTION_SAMPLES_PER_FRAME: usize = 8;

/// 投影发布系统集合：固定步 tick 与不依赖固定步的授权刷新发布系统均归属此集合。
///
/// `game-core` 可在 `ProjectionPublish` 之前同步 AOI/所有权变更，再让投影发布。
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProjectionPublish;

/// 显式可选资源标记：把投影数据发布推迟到 `PostUpdate` 的 [`ProjectionPublish`]。
///
/// 启用后 `FixedPostUpdate` 仅保持固定步计时与故障断开/隔离，不会按上一帧可见集
/// 入队任何投影数据；`PostUpdate` 合并同帧多个固定步只发布最新完整步。即使本帧
/// 没有新固定步，`PostUpdate` 仍正常发布撤权/所有权/订阅刷新。未插入该资源时
/// 保持原有固定步即时发布路径。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeferProjectionUntilPostUpdate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectionSimulationGate {
    Healthy,
    MidStep,
    Faulted,
}

fn projection_simulation_gate(world: &World) -> ProjectionSimulationGate {
    match world.get_resource::<SimulationState>() {
        Some(state) if state.fault().is_some() => ProjectionSimulationGate::Faulted,
        Some(state) if state.in_step() => ProjectionSimulationGate::MidStep,
        _ => ProjectionSimulationGate::Healthy,
    }
}

/// 每次收到完整投影帧后发出的采样消息。
///
/// 供表现层在一个渲染帧内按顺序消费多个固定步（或同一 tick 的撤权刷新），
/// 不依赖传输序号，也不在接收端缓存无界历史。
#[derive(Message, Clone, Debug, PartialEq)]
pub struct ProjectionSample {
    /// 该帧的权威模拟 tick。
    pub tick: u64,
    /// 完整帧应用后的投影状态快照。
    pub state: ProjectedState,
    /// 与状态匹配的公共字段目录。
    pub catalog: PublicFieldCatalog,
}

/// 客户端到服务器的投影控制消息。
///
/// 不包含观察者、连接或授权字段：服务器只按 Replicon 验证过的消息来源连接
/// 找到对应观察者，因此只能影响该连接自身。
#[derive(Message, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectionUpstream {
    /// 已成功应用某帧后的累计确认。
    Ack {
        /// 会话裸值。
        session: u64,
        /// 已应用帧序号裸值。
        sequence: u64,
    },
    /// 接收失败或跳号后的显式全量重同步请求。
    RequestResync {
        /// 客户端当前会话（若已握手）。
        session: Option<u64>,
    },
}

/// 服务器侧连接与观察者的独立绑定标记。
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectionObserver(pub ObserverId);

/// 单连接投影状态摘要，便于服务器诊断与验收。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionConnectionStatus {
    pub observer: ObserverId,
    pub session: SessionId,
    pub catalog_version: Option<CatalogVersion>,
    pub pending_frames: usize,
    pub pending_bytes: usize,
    pub resync_pending: bool,
    pub handshakes_sent: u64,
    pub frames_sent: u64,
    pub resyncs_sent: u64,
    pub acks_applied: u64,
    pub resync_requests_received: u64,
    pub backlog_rebuilds: u64,
    pub last_error: Option<WireError>,
}

struct PendingFrame {
    sequence: FrameSequence,
    bytes: usize,
}

struct ProjectionConnection {
    observer: ObserverId,
    session: SessionId,
    bind_sent: bool,
    authorization_dirty: bool,
    last_sent_catalog: Option<PublicFieldCatalog>,
    last_sent_sequence: Option<FrameSequence>,
    pending: VecDeque<PendingFrame>,
    pending_bytes: usize,
    resync_requested: bool,
    rebuild_required: bool,
    handshakes_sent: u64,
    frames_sent: u64,
    resyncs_sent: u64,
    acks_applied: u64,
    resync_requests_received: u64,
    backlog_rebuilds: u64,
    last_error: Option<WireError>,
}

impl ProjectionConnection {
    fn new(observer: ObserverId, session: SessionId) -> Self {
        Self {
            observer,
            session,
            bind_sent: false,
            authorization_dirty: true,
            last_sent_catalog: None,
            last_sent_sequence: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            resync_requested: false,
            rebuild_required: false,
            handshakes_sent: 0,
            frames_sent: 0,
            resyncs_sent: 0,
            acks_applied: 0,
            resync_requests_received: 0,
            backlog_rebuilds: 0,
            last_error: None,
        }
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    fn would_exceed(&self, config: ProjectionNetConfig, bytes: usize) -> bool {
        self.pending.len().saturating_add(1) > config.max_pending_frames
            || self.pending_bytes.saturating_add(bytes) > config.max_pending_bytes
    }

    fn push_pending(&mut self, sequence: FrameSequence, bytes: usize) {
        self.pending.push_back(PendingFrame { sequence, bytes });
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
    }

    fn acknowledge_through(&mut self, sequence: FrameSequence) {
        while self
            .pending
            .front()
            .is_some_and(|pending| pending.sequence <= sequence)
        {
            if let Some(pending) = self.pending.pop_front() {
                self.pending_bytes = self.pending_bytes.saturating_sub(pending.bytes);
            }
        }
    }

    fn record_error(&mut self, error: impl Into<WireError>) {
        self.last_error = Some(error.into());
    }

    fn status(&self) -> ProjectionConnectionStatus {
        ProjectionConnectionStatus {
            observer: self.observer,
            session: self.session,
            catalog_version: self
                .last_sent_catalog
                .as_ref()
                .map(|catalog| catalog.version),
            pending_frames: self.pending.len(),
            pending_bytes: self.pending_bytes,
            resync_pending: self.resync_requested || self.rebuild_required,
            handshakes_sent: self.handshakes_sent,
            frames_sent: self.frames_sent,
            resyncs_sent: self.resyncs_sent,
            acks_applied: self.acks_applied,
            resync_requests_received: self.resync_requests_received,
            backlog_rebuilds: self.backlog_rebuilds,
            last_error: self.last_error.clone(),
        }
    }
}

/// 服务器端投影权威资源。
///
/// 持有唯一 [`Projection`] 与逐连接绑定。订阅、所有权与会话都由服务器方法决定；
/// 客户端不能通过消息携带或请求权威绑定。
#[derive(Resource)]
pub struct ProjectionAuthority {
    projection: Projection,
    config: ProjectionNetConfig,
    next_observer: u64,
    connections: BTreeMap<Entity, ProjectionConnection>,
    /// 已因失去授权而请求断开、但底层连接实体尚未移除的客户端；重连前禁止重绑。
    disconnecting: BTreeSet<Entity>,
    /// 延迟发布模式下，自上次 PostUpdate 发布以来已完成的固定步数量。
    deferred_fixed_steps: u64,
}

impl ProjectionAuthority {
    fn new(projection: Projection, config: ProjectionNetConfig) -> Self {
        Self {
            projection,
            config: config.normalized(),
            next_observer: 1,
            connections: BTreeMap::new(),
            disconnecting: BTreeSet::new(),
            deferred_fixed_steps: 0,
        }
    }

    /// 生效预算。
    #[must_use]
    pub fn config(&self) -> ProjectionNetConfig {
        self.config
    }

    /// 服务器为连接分配的独立观察者。
    #[must_use]
    pub fn observer_for(&self, client: Entity) -> Option<ObserverId> {
        self.connections.get(&client).map(|conn| conn.observer)
    }

    /// 连接当前活跃会话。
    #[must_use]
    pub fn session_for(&self, client: Entity) -> Option<SessionId> {
        self.connections.get(&client).map(|conn| conn.session)
    }

    /// 已绑定授权连接数量。
    #[must_use]
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// 每连接投影状态摘要。
    #[must_use]
    pub fn connection_status(&self, client: Entity) -> Option<ProjectionConnectionStatus> {
        self.connections
            .get(&client)
            .map(ProjectionConnection::status)
    }

    /// 服务器为指定连接订阅实体；未绑定/未授权连接返回 `false`。
    pub fn subscribe_client(&mut self, client: Entity, entity: StableEntityId) -> bool {
        let Some(observer) = self.observer_for(client) else {
            return false;
        };
        let changed = self.projection.subscribe(observer, entity);
        if changed {
            self.mark_authorization_dirty();
        }
        changed
    }

    /// 服务器取消指定连接对实体的订阅。
    pub fn unsubscribe_client(&mut self, client: Entity, entity: StableEntityId) -> bool {
        let Some(observer) = self.observer_for(client) else {
            return false;
        };
        let changed = self.projection.unsubscribe(observer, entity);
        if changed {
            self.mark_authorization_dirty();
        }
        changed
    }

    /// 服务器设置单一所有者连接；`None` 清除所有权。
    ///
    /// 只有已绑定授权连接可成为所有者；未知连接不会影响当前授权。
    pub fn set_owner(&mut self, entity: StableEntityId, owner: Option<Entity>) -> bool {
        let changed = match owner {
            Some(client) => {
                let Some(observer) = self.observer_for(client) else {
                    return false;
                };
                self.projection.set_owner(entity, Some(observer))
            }
            None => self.projection.set_owner(entity, None),
        };
        if changed {
            self.mark_authorization_dirty();
        }
        changed
    }

    /// 服务器追加所有者连接。
    pub fn grant_owner(&mut self, entity: StableEntityId, client: Entity) -> bool {
        let Some(observer) = self.observer_for(client) else {
            return false;
        };
        let changed = self.projection.grant_owner(entity, observer);
        if changed {
            self.mark_authorization_dirty();
        }
        changed
    }

    /// 服务器撤销所有者连接。
    pub fn revoke_owner(&mut self, entity: StableEntityId, client: Entity) -> bool {
        let Some(observer) = self.observer_for(client) else {
            return false;
        };
        let changed = self.projection.revoke_owner(entity, observer);
        if changed {
            self.mark_authorization_dirty();
        }
        changed
    }

    fn mark_authorization_dirty(&mut self) {
        for conn in self.connections.values_mut() {
            conn.authorization_dirty = true;
        }
    }

    /// 请求仅向该连接发送一次全量重同步（服务器侧维护/诊断用）。
    pub fn request_resync(&mut self, client: Entity) -> bool {
        let Some(conn) = self.connections.get_mut(&client) else {
            return false;
        };
        conn.resync_requested = true;
        true
    }

    /// 逐连接投影交付状态。
    #[must_use]
    pub fn delivery_status(&self, client: Entity) -> Option<DeliveryStatus> {
        let observer = self.observer_for(client)?;
        self.projection.delivery_status(observer)
    }

    /// 只读访问底层投影器（不暴露可变权威操作）。
    #[must_use]
    pub fn projection(&self) -> &Projection {
        &self.projection
    }

    fn bind_client(&mut self, client: Entity) -> Option<ObserverId> {
        if self.connections.contains_key(&client) {
            return self.connections.get(&client).map(|conn| conn.observer);
        }
        let observer = ObserverId::new(self.next_observer);
        self.next_observer = match self.next_observer.checked_add(1) {
            Some(next) => next,
            None => {
                error!("projection observer id exhausted; refusing client binding");
                return None;
            }
        };
        match self.projection.connect(observer) {
            Ok(session) => {
                self.connections
                    .insert(client, ProjectionConnection::new(observer, session));
                Some(observer)
            }
            Err(error) => {
                error!("failed to bind projection observer {observer}: {error}");
                None
            }
        }
    }

    fn disconnect_client(&mut self, client: Entity) {
        if let Some(conn) = self.connections.remove(&client) {
            self.projection.disconnect(conn.observer);
        }
    }

    fn handle_upstream(&mut self, client: Entity, message: &ProjectionUpstream) {
        let Self {
            projection,
            connections,
            ..
        } = self;
        let Some(conn) = connections.get_mut(&client) else {
            return;
        };
        match message {
            ProjectionUpstream::Ack { session, sequence } => {
                if *session != conn.session.get() {
                    conn.record_error(WireError::Malformed(format!(
                        "ack session {session} 与当前投影会话 {} 不一致",
                        conn.session.get()
                    )));
                    conn.resync_requested = true;
                    return;
                }
                let acknowledged = conn
                    .pending
                    .iter()
                    .find(|pending| pending.sequence.get() == *sequence)
                    .map(|pending| pending.sequence)
                    .or_else(|| {
                        conn.last_sent_sequence
                            .filter(|last| last.get() == *sequence)
                    });
                let Some(sequence) = acknowledged else {
                    if let Some(last) = conn.last_sent_sequence {
                        if *sequence > last.get() {
                            conn.record_error(WireError::Malformed(
                                "ack sequence exceeds last sent projection frame".into(),
                            ));
                            conn.resync_requested = true;
                        }
                    }
                    return;
                };
                match projection.acknowledge(conn.observer, conn.session, sequence) {
                    Ok(()) => {
                        conn.acknowledge_through(sequence);
                        conn.acks_applied = conn.acks_applied.saturating_add(1);
                        conn.last_error = None;
                    }
                    Err(error) => {
                        conn.record_error(WireError::Projection(error));
                        conn.resync_requested = true;
                    }
                }
            }
            ProjectionUpstream::RequestResync { session } => {
                if let Some(session) = session {
                    if *session != conn.session.get() {
                        conn.record_error(WireError::Malformed(format!(
                            "resync session {session} 与当前投影会话 {} 不一致",
                            conn.session.get()
                        )));
                        conn.resync_requested = true;
                        return;
                    }
                }
                conn.resync_requested = true;
                conn.resync_requests_received = conn.resync_requests_received.saturating_add(1);
            }
        }
    }

    /// 返回 `false` 表示该连接发生不可恢复的编码/预算错误，必须立即断开清理。
    fn step_connection(
        &mut self,
        client: Entity,
        world: &World,
        outbound: &mut Vec<(Entity, ProjectionDownstream)>,
    ) -> bool {
        let Self {
            projection,
            config,
            connections,
            ..
        } = self;
        let Some(conn) = connections.get_mut(&client) else {
            return true;
        };
        let config = *config;
        let tick = authoritative_projection_tick(world);
        conn.authorization_dirty = false;

        // 服务器分配的绑定必须先于目录/数据字节；同一有序可靠通道仅发给该连接。
        if !conn.bind_sent {
            conn.bind_sent = true;
            outbound.push((
                client,
                ProjectionDownstream::Bind {
                    observer: conn.observer.get(),
                    session: conn.session.get(),
                },
            ));
        }

        let was_rebuild = conn.resync_requested || conn.rebuild_required;
        // 出错后的全量重建必须连目录一起刷新：即使服务端记得已经发送过旧目录，
        // 客户端也可能因丢失/错误而请求重建，因此强制重发当前目录握手。
        if was_rebuild {
            conn.last_sent_catalog = None;
        }

        // 先目录：刷新当前授权目录；若内容/版本变化，先编码并排队握手，
        // 握手失败则不发送使用新目录版本的任何帧（撤权优先且不会先帧后目录）。
        let catalog = match projection.refresh_public_catalog(conn.observer) {
            Ok(catalog) => catalog,
            Err(error) => {
                conn.record_error(error);
                conn.clear_pending();
                if was_rebuild {
                    return false;
                }
                conn.rebuild_required = true;
                return true;
            }
        };
        if conn.last_sent_catalog.as_ref() != Some(&catalog) {
            match projection.encode_handshake(conn.observer, config.max_wire_bytes) {
                Ok(bytes) => {
                    outbound.push((client, ProjectionDownstream::Bytes { tick, bytes }));
                    conn.last_sent_catalog = Some(catalog);
                    conn.handshakes_sent = conn.handshakes_sent.saturating_add(1);
                }
                Err(error) => {
                    conn.record_error(error);
                    conn.clear_pending();
                    if was_rebuild {
                        return false;
                    }
                    conn.rebuild_required = true;
                    return true;
                }
            }
        }

        let rebuild = conn.resync_requested || conn.rebuild_required;
        if rebuild {
            conn.resync_requested = false;
            conn.rebuild_required = false;
            let frame = match projection.resync_observer(world, conn.observer) {
                Ok(frame) => frame,
                Err(error) => {
                    conn.record_error(error);
                    conn.clear_pending();
                    return false;
                }
            };
            let chunks = match projection.encode_frame_chunks(
                conn.observer,
                &frame,
                config.max_wire_bytes,
            ) {
                Ok(chunks) => chunks,
                Err(error) => {
                    conn.record_error(error);
                    conn.clear_pending();
                    return false;
                }
            };
            let total_bytes = match chunks
                .iter()
                .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()))
            {
                Some(total) => total,
                None => {
                    conn.record_error(WireError::OverBudget {
                        actual: usize::MAX,
                        limit: config.max_pending_bytes,
                    });
                    conn.clear_pending();
                    return false;
                }
            };
            // FullResync 在客户端替换全部帧外状态，之前未确认的增量帧不再需要保留。
            conn.clear_pending();
            if conn.would_exceed(config, total_bytes) {
                conn.record_error(WireError::OverBudget {
                    actual: total_bytes,
                    limit: config.max_pending_bytes,
                });
                conn.backlog_rebuilds = conn.backlog_rebuilds.saturating_add(1);
                // 单帧全量重同步本身已超预算：继续重建只会无限循环并保留旧授权。
                return false;
            }
            conn.push_pending(frame.sequence, total_bytes);
            conn.last_sent_sequence = Some(frame.sequence);
            conn.frames_sent = conn.frames_sent.saturating_add(1);
            conn.resyncs_sent = conn.resyncs_sent.saturating_add(1);
            for bytes in chunks {
                outbound.push((client, ProjectionDownstream::Bytes { tick, bytes }));
            }
            return true;
        }

        let frame = match projection.refresh_observer(world, conn.observer) {
            Ok(frame) => frame,
            Err(error) => {
                conn.record_error(error);
                conn.clear_pending();
                conn.rebuild_required = true;
                return true;
            }
        };
        let chunks =
            match projection.encode_frame_chunks(conn.observer, &frame, config.max_wire_bytes) {
                Ok(chunks) => chunks,
                Err(error) => {
                    conn.record_error(error);
                    conn.clear_pending();
                    conn.rebuild_required = true;
                    return true;
                }
            };
        let total_bytes = match chunks
            .iter()
            .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()))
        {
            Some(total) => total,
            None => {
                conn.record_error(WireError::OverBudget {
                    actual: usize::MAX,
                    limit: config.max_pending_bytes,
                });
                conn.clear_pending();
                conn.rebuild_required = true;
                return true;
            }
        };
        if conn.would_exceed(config, total_bytes) {
            conn.record_error(WireError::OverBudget {
                actual: conn.pending_bytes.saturating_add(total_bytes),
                limit: config.max_pending_bytes,
            });
            conn.clear_pending();
            conn.rebuild_required = true;
            conn.backlog_rebuilds = conn.backlog_rebuilds.saturating_add(1);
            return true;
        }
        conn.push_pending(frame.sequence, total_bytes);
        conn.last_sent_sequence = Some(frame.sequence);
        conn.frames_sent = conn.frames_sent.saturating_add(1);
        for bytes in chunks {
            outbound.push((client, ProjectionDownstream::Bytes { tick, bytes }));
        }
        true
    }
}

/// 客户端侧投影接收资源：只持有本地 [`WireReceiver`]，不持有权威投影器。
///
/// 观察者与会话完全由服务器经 [`ProjectionDownstream::Bind`] 分配；收到绑定前
/// 不会建立接收器或接受目录/数据，绑定建立后拒绝会话中途替换与旧会话重放。
#[derive(Resource)]
pub struct ProjectionClient {
    max_wire_bytes: usize,
    observer: Option<ObserverId>,
    bound_session: Option<u64>,
    receiver: Option<WireReceiver>,
    pending_chunk_tick: Option<u64>,
    highest_session: u64,
    last_error: Option<WireError>,
    handshakes_received: u64,
    frames_applied: u64,
    acks_sent: u64,
    resync_requests_sent: u64,
}

impl ProjectionClient {
    fn new(config: ProjectionNetConfig) -> Self {
        Self {
            max_wire_bytes: config.normalized().max_wire_bytes,
            observer: None,
            bound_session: None,
            receiver: None,
            pending_chunk_tick: None,
            highest_session: 0,
            last_error: None,
            handshakes_received: 0,
            frames_applied: 0,
            acks_sent: 0,
            resync_requests_sent: 0,
        }
    }

    /// 服务器分配给本连接的观察者；尚未收到绑定或已断线时为 `None`。
    #[must_use]
    pub fn observer(&self) -> Option<ObserverId> {
        self.observer
    }

    /// 底层接收器（含会话、目录与投影状态）；尚未绑定时为 `None`。
    #[must_use]
    pub fn receiver(&self) -> Option<&WireReceiver> {
        self.receiver.as_ref()
    }

    /// 当前本地投影状态；尚未绑定时为 `None`。
    #[must_use]
    pub fn state(&self) -> Option<&ProjectedState> {
        self.receiver.as_ref().map(WireReceiver::state)
    }

    /// 当前已握手公共字段目录。
    #[must_use]
    pub fn catalog(&self) -> Option<&PublicFieldCatalog> {
        self.receiver.as_ref().and_then(WireReceiver::catalog)
    }

    /// 最近一次接收/应用错误；成功接收后清空。
    #[must_use]
    pub fn last_error(&self) -> Option<&WireError> {
        self.last_error.as_ref()
    }

    /// 成功接收的目录握手次数。
    #[must_use]
    pub fn handshakes_received(&self) -> u64 {
        self.handshakes_received
    }

    /// 成功应用的帧数。
    #[must_use]
    pub fn frames_applied(&self) -> u64 {
        self.frames_applied
    }

    /// 已发送的 ACK 数。
    #[must_use]
    pub fn acks_sent(&self) -> u64 {
        self.acks_sent
    }

    /// 已发送的重同步请求数。
    #[must_use]
    pub fn resync_requests_sent(&self) -> u64 {
        self.resync_requests_sent
    }

    fn bind_observer(&mut self, raw_observer: u64, raw_session: u64) -> Result<(), WireError> {
        if raw_observer == 0 || raw_session == 0 {
            return Err(WireError::Malformed(
                "服务器分配的观察者/会话绑定不能为 0".into(),
            ));
        }
        let observer = ObserverId::new(raw_observer);
        if let Some(current_observer) = self.observer {
            let current_session = self.bound_session.expect("已绑定观察者必须同时绑定会话");
            if current_observer == observer && current_session == raw_session {
                return Ok(());
            }
            if current_observer != observer {
                return Err(WireError::WrongObserver {
                    expected: current_observer,
                    actual: observer,
                });
            }
            return Err(WireError::Malformed(format!(
                "拒绝会话中途替换绑定：观察者 {observer} 会话 {current_session} -> {raw_session}"
            )));
        }
        if raw_session <= self.highest_session {
            return Err(WireError::Malformed(format!(
                "拒绝旧会话绑定 {raw_session}（已见最高会话 {}）",
                self.highest_session
            )));
        }
        self.highest_session = raw_session;
        self.observer = Some(observer);
        self.bound_session = Some(raw_session);
        self.receiver = Some(WireReceiver::new(observer, self.max_wire_bytes));
        self.pending_chunk_tick = None;
        self.last_error = None;
        Ok(())
    }

    fn fail(&mut self, error: WireError, session: Option<u64>) -> ProjectionUpstream {
        self.last_error = Some(error);
        self.resync_requests_sent = self.resync_requests_sent.saturating_add(1);
        ProjectionUpstream::RequestResync { session }
    }

    fn receive_bytes(
        &mut self,
        tick: u64,
        bytes: &[u8],
    ) -> (Option<ProjectionUpstream>, Option<ProjectionSample>) {
        let Some(bound_session) = self.bound_session else {
            return (
                Some(self.fail(
                    WireError::Malformed("尚未收到服务器观察者/会话绑定，拒绝目录/数据".into()),
                    None,
                )),
                None,
            );
        };
        let Some(receiver) = self.receiver.as_ref() else {
            return (
                Some(self.fail(
                    WireError::Malformed("尚未收到服务器观察者/会话绑定，拒绝目录/数据".into()),
                    Some(bound_session),
                )),
                None,
            );
        };
        // 在副本上校验并应用，确保跨观察者/旧会话/错误字节不会污染当前基线。
        let mut candidate = receiver.clone();
        let receive = match candidate.receive_chunked(bytes) {
            Ok(receive) => receive,
            Err(error) => {
                // 失败会清理暂存分片；提交清理后副本，但会话/状态仍为未污染版本。
                self.receiver = Some(candidate);
                self.pending_chunk_tick = None;
                return (Some(self.fail(error, Some(bound_session))), None);
            }
        };
        let incoming_session = match receive {
            WireChunkReceive::Handshake { session, .. }
            | WireChunkReceive::ChunkPending { session, .. }
            | WireChunkReceive::Frame { session, .. } => session,
        };
        if incoming_session.get() != bound_session {
            let error = match receiver.state().session() {
                Some(active) if incoming_session < active => WireError::StaleSession {
                    incoming: incoming_session,
                    highest: active,
                },
                Some(active) => WireError::SessionMismatch {
                    expected: active,
                    actual: incoming_session,
                },
                None => WireError::Malformed(format!(
                    "拒绝跨会话消息 {}（绑定会话 {bound_session}）",
                    incoming_session.get()
                )),
            };
            return (Some(self.fail(error, Some(bound_session))), None);
        }
        match receive {
            WireChunkReceive::Handshake { .. } => {
                self.receiver = Some(candidate);
                self.pending_chunk_tick = None;
                self.handshakes_received = self.handshakes_received.saturating_add(1);
                self.last_error = None;
                (None, None)
            }
            WireChunkReceive::ChunkPending { .. } => {
                if let Some(pending_tick) = self.pending_chunk_tick {
                    if pending_tick != tick {
                        let error = WireError::Malformed(format!(
                            "分片帧 tick {tick} 与已暂存帧 tick {pending_tick} 不一致"
                        ));
                        return (Some(self.fail(error, Some(bound_session))), None);
                    }
                }
                self.receiver = Some(candidate);
                if self.pending_chunk_tick.is_none() {
                    self.pending_chunk_tick = Some(tick);
                }
                self.last_error = None;
                // 分片未完整重组：不确认、不发采样。
                (None, None)
            }
            WireChunkReceive::Frame {
                session, sequence, ..
            } => {
                if let Some(pending_tick) = self.pending_chunk_tick {
                    if pending_tick != tick {
                        let error = WireError::Malformed(format!(
                            "完整帧 tick {tick} 与已暂存帧 tick {pending_tick} 不一致"
                        ));
                        return (Some(self.fail(error, Some(bound_session))), None);
                    }
                }
                self.receiver = Some(candidate);
                self.pending_chunk_tick = None;
                self.frames_applied = self.frames_applied.saturating_add(1);
                self.last_error = None;
                self.acks_sent = self.acks_sent.saturating_add(1);
                let receiver = self.receiver.as_ref().expect("完整帧提交后接收器必须存在");
                let sample = ProjectionSample {
                    tick,
                    state: receiver.state().clone(),
                    catalog: receiver
                        .catalog()
                        .cloned()
                        .expect("完整帧应用前必须已有目录"),
                };
                (
                    Some(ProjectionUpstream::Ack {
                        session: session.get(),
                        sequence: sequence.get(),
                    }),
                    Some(sample),
                )
            }
        }
    }

    fn handle_downstream(
        &mut self,
        message: &ProjectionDownstream,
    ) -> (Option<ProjectionUpstream>, Option<ProjectionSample>) {
        match message {
            ProjectionDownstream::Bind { observer, session } => {
                if let Err(error) = self.bind_observer(*observer, *session) {
                    self.last_error = Some(error);
                }
                (None, None)
            }
            ProjectionDownstream::Bytes { tick, bytes } => self.receive_bytes(*tick, bytes),
        }
    }

    fn disconnect(&mut self) {
        self.observer = None;
        self.bound_session = None;
        self.receiver = None;
        self.pending_chunk_tick = None;
        self.last_error = None;
    }
}

/// 副本角色标记；服务器权威插件拒绝与此角色共存。
#[derive(Resource, Default)]
pub struct ProjectionReplicaRole;

/// 安装服务器侧投影权威。
///
/// 调用者需先把 `CompiledSimulation` 与 [`DynamicWorld`] 绑定到服务器 `World`，
/// 并在安装前配置精确固定步长。插件要求 Replicon 已安装且 `AuthMethod` 为
/// `ProtocolCheck`；它会向协议哈希加入投影线协议版本、预算与固定步长。
pub struct ProjectionServerPlugin {
    compiled: CompiledSimulation,
    dynamic: DynamicWorld,
    config: ProjectionNetConfig,
}

impl ProjectionServerPlugin {
    /// 使用默认预算创建服务器插件。
    pub fn new(compiled: CompiledSimulation, dynamic: DynamicWorld) -> Self {
        Self::with_config(compiled, dynamic, ProjectionNetConfig::default())
    }

    /// 使用显式网络预算创建服务器插件。
    pub fn with_config(
        compiled: CompiledSimulation,
        dynamic: DynamicWorld,
        config: ProjectionNetConfig,
    ) -> Self {
        Self {
            compiled,
            dynamic,
            config: config.normalized(),
        }
    }
}

impl Plugin for ProjectionServerPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            !app.world().contains_resource::<ProjectionReplicaRole>(),
            "副本应用不得安装投影权威；ProjectionServerPlugin 只能用于服务器权威"
        );
        assert!(
            !app.world().contains_resource::<ProjectionAuthority>(),
            "投影权威只能安装一次"
        );
        install_projection_protocol(app, self.config);
        let projection = Projection::from_compiled(app.world_mut(), &self.compiled, &self.dynamic)
            .expect("ProjectionServerPlugin 需要已绑定且与视图/定义一致的 World");
        app.insert_resource(ProjectionAuthority::new(projection, self.config))
            .insert_resource(ProjectionFixedStepCount::default())
            .add_systems(First, reject_replica_authority)
            .add_systems(PreUpdate, reject_replica_authority)
            .add_systems(
                PreUpdate,
                (receive_projection_upstream, cleanup_projection_authority)
                    .after(ServerSystems::Receive),
            )
            .add_systems(
                FixedPostUpdate,
                advance_projection_fixed_step_count.before(project_authority_tick),
            )
            .add_systems(
                FixedPostUpdate,
                project_authority_tick.in_set(ProjectionPublish),
            )
            .add_systems(
                PostUpdate,
                flush_projection_authorization_changes
                    .before(ServerSystems::Send)
                    .in_set(ProjectionPublish),
            )
            .add_systems(OnExit(ServerState::Running), disconnect_all_clients);
    }
}

/// 安装客户端侧投影接收器。
///
/// 客户端只接收目录/帧并回 ACK 或重同步请求，不能安装权威投影器，也不能发送
/// 订阅、所有权或观察者/会话绑定。观察者与会话由服务器通过有序可靠的
/// [`ProjectionDownstream::Bind`] 分配，客户端无需也不能预先猜测 ID。
pub struct ProjectionClientPlugin {
    config: ProjectionNetConfig,
}

impl Default for ProjectionClientPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectionClientPlugin {
    /// 使用默认预算创建客户端插件。
    pub fn new() -> Self {
        Self::with_config(ProjectionNetConfig::default())
    }

    /// 使用显式网络预算创建客户端插件。
    pub fn with_config(config: ProjectionNetConfig) -> Self {
        Self {
            config: config.normalized(),
        }
    }
}

impl Plugin for ProjectionClientPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            !app.world().contains_resource::<ProjectionAuthority>(),
            "副本不能与投影权威共存于同一应用"
        );
        assert!(
            !app.world().contains_resource::<ProjectionReplicaRole>(),
            "投影客户端插件只能安装一次"
        );
        install_projection_protocol(app, self.config);
        app.add_message::<ProjectionSample>()
            .insert_resource(ProjectionReplicaRole)
            .insert_resource(ProjectionClient::new(self.config))
            .add_systems(
                PreUpdate,
                receive_projection_downstream.after(ClientSystems::Receive),
            )
            .add_systems(OnExit(ClientState::Connected), disconnect_projection_client);
    }
}

fn install_projection_protocol(app: &mut App, config: ProjectionNetConfig) {
    assert!(
        app.world().contains_resource::<ProtocolHasher>(),
        "Projection 网络插件必须在 RepliconPlugins 之后安装"
    );
    let auth = app
        .world()
        .get_resource::<AuthMethod>()
        .copied()
        .expect("Projection 网络插件必须在 RepliconPlugins 之后安装");
    assert_eq!(
        auth,
        AuthMethod::ProtocolCheck,
        "投影网络要求 Replicon AuthMethod::ProtocolCheck，不能绕过协议身份校验"
    );
    let fixed_step = app
        .world()
        .get_resource::<Time<Fixed>>()
        .expect("投影网络需要 Time<Fixed> 固定步时钟")
        .timestep();
    assert!(!fixed_step.is_zero(), "投影网络要求非零固定步长");
    let identity = ProjectionProtocolIdentity::new(fixed_step, config);
    if let Some(existing) = app
        .world()
        .get_resource::<ProjectionProtocolRegistration>()
        .copied()
    {
        assert_eq!(
            existing.0, identity,
            "同一应用内的投影协议身份/固定步/预算必须一致"
        );
        return;
    }
    app.world_mut()
        .resource_mut::<ProtocolHasher>()
        .add_custom(identity);
    app.add_server_message::<ProjectionDownstream>(Channel::Ordered)
        .add_client_message::<ProjectionUpstream>(Channel::Ordered)
        .make_message_independent::<ProjectionDownstream>();
    app.insert_resource(ProjectionFixedStep(fixed_step))
        .insert_resource(ProjectionProtocolRegistration(identity))
        .add_systems(First, lock_projection_fixed_step)
        .add_systems(PreUpdate, lock_projection_fixed_step)
        .add_systems(FixedPreUpdate, lock_projection_fixed_step);
}

fn lock_projection_fixed_step(
    negotiated: Res<ProjectionFixedStep>,
    mut fixed: ResMut<Time<Fixed>>,
) {
    if fixed.timestep() != negotiated.0 {
        warn!(
            "Restoring projection fixed timestep to negotiated {:?}",
            negotiated.0
        );
        fixed.set_timestep(negotiated.0);
    }
}

fn reject_replica_authority(client_state: Res<State<ClientState>>) {
    assert!(
        matches!(client_state.get(), ClientState::Disconnected),
        "副本应用不得运行投影权威系统"
    );
}

fn receive_projection_upstream(
    mut incoming: MessageReader<FromClient<ProjectionUpstream>>,
    mut authority: ResMut<ProjectionAuthority>,
    authorized: Query<(), (With<ConnectedClient>, With<AuthorizedClient>)>,
) {
    for message in incoming.read() {
        let Some(client) = message.client_id.entity() else {
            continue;
        };
        if authorized.get(client).is_err() {
            continue;
        }
        authority.handle_upstream(client, &message.message);
    }
}

fn authorized_projection_clients(world: &mut World) -> Vec<Entity> {
    let mut query =
        world.query_filtered::<Entity, (With<ConnectedClient>, With<AuthorizedClient>)>();
    query.iter(world).collect()
}

fn prune_stale_projection_connections(
    world: &mut World,
    authority: &mut ProjectionAuthority,
    authorized: &[Entity],
) {
    // 连接实体已经消失（真正断线/重连完成）后释放隔离标记。
    let released: Vec<Entity> = authority
        .disconnecting
        .iter()
        .copied()
        .filter(|client| world.get::<ConnectedClient>(*client).is_none())
        .collect();
    for client in released {
        authority.disconnecting.remove(&client);
    }

    let stale: Vec<Entity> = authority
        .connections
        .keys()
        .copied()
        .filter(|client| !authorized.contains(client))
        .collect();
    for client in stale {
        // ConnectedClient 仍在但授权被撤回：对端仍保持已授权历史，必须请求底层断开并
        // 隔离到真实重连；否则重授时对端会拒绝新观察者绑定并继续持有旧历史。
        let connected = world.get::<ConnectedClient>(client).is_some();
        authority.disconnect_client(client);
        if let Ok(mut entity) = world.get_entity_mut(client) {
            entity.remove::<ProjectionObserver>();
        }
        if connected {
            authority.disconnecting.insert(client);
            if let Some(mut disconnects) = world.get_resource_mut::<Messages<DisconnectRequest>>() {
                disconnects.write(DisconnectRequest { client });
            }
        }
    }
}

fn bind_authorized_projection_clients(
    world: &mut World,
    authority: &mut ProjectionAuthority,
    authorized: &[Entity],
) {
    let mut newly_bound = Vec::new();
    for &client in authorized {
        if authority.disconnecting.contains(&client) {
            continue;
        }
        if !authority.connections.contains_key(&client) {
            if let Some(observer) = authority.bind_client(client) {
                newly_bound.push((client, observer));
            }
        }
    }
    for (client, observer) in newly_bound {
        if let Ok(mut entity) = world.get_entity_mut(client) {
            entity.insert(ProjectionObserver(observer));
        }
    }
}

fn flush_projection_outbound(
    world: &mut World,
    authority: &mut ProjectionAuthority,
    clients: Vec<Entity>,
) {
    let mut outbound = Vec::new();
    let mut failed = BTreeSet::new();
    for client in clients {
        if !authority.step_connection(client, &*world, &mut outbound) {
            failed.insert(client);
        }
    }
    for &client in &failed {
        authority.disconnect_client(client);
        if let Ok(mut entity) = world.get_entity_mut(client) {
            entity.remove::<ProjectionObserver>();
        }
        if let Some(mut disconnects) = world.get_resource_mut::<Messages<DisconnectRequest>>() {
            disconnects.write(DisconnectRequest { client });
        }
    }
    // 本轮失败/将断开的连接不得再收到任何已排队消息（包括本轮已排队的握手）。
    // BTreeSet 使过滤为 O(outbound log failed)，失败连接多时也不会退化为二次。
    outbound.retain(|(client, _)| !failed.contains(client));
    if !outbound.is_empty() {
        let mut messages = world.resource_mut::<Messages<ToClients<ProjectionDownstream>>>();
        for (client, message) in outbound {
            messages.write(ToClients {
                targets: SendTargets::Single(ClientId::Client(client)),
                message,
            });
        }
    }
}

fn advance_projection_fixed_step_count(
    simulation: Option<Res<SimulationState>>,
    mut count: ResMut<ProjectionFixedStepCount>,
) {
    if simulation.is_none() {
        count.0 = count.0.saturating_add(1);
    }
}

fn cleanup_projection_authority(world: &mut World) {
    let authorized = authorized_projection_clients(world);
    world.resource_scope(|world, mut authority: Mut<ProjectionAuthority>| {
        prune_stale_projection_connections(world, &mut authority, &authorized);
    });
}

fn disconnect_all_clients(
    mut commands: Commands,
    mut authority: ResMut<ProjectionAuthority>,
    observers: Query<Entity, With<ProjectionObserver>>,
) {
    let clients: Vec<Entity> = authority.connections.keys().copied().collect();
    for client in clients {
        authority.disconnect_client(client);
    }
    authority.disconnecting.clear();
    authority.deferred_fixed_steps = 0;
    for entity in &observers {
        commands.entity(entity).remove::<ProjectionObserver>();
    }
}

fn disconnect_faulted_projection_connections(
    world: &mut World,
    authority: &mut ProjectionAuthority,
) {
    let clients: Vec<Entity> = authority.connections.keys().copied().collect();
    for client in clients {
        let connected = world.get::<ConnectedClient>(client).is_some();
        authority.disconnect_client(client);
        if let Ok(mut entity) = world.get_entity_mut(client) {
            entity.remove::<ProjectionObserver>();
        }
        if connected {
            authority.disconnecting.insert(client);
            if let Some(mut disconnects) = world.get_resource_mut::<Messages<DisconnectRequest>>() {
                disconnects.write(DisconnectRequest { client });
            }
        }
    }
}

fn project_authority_tick(world: &mut World) {
    let gate = projection_simulation_gate(world);
    if gate == ProjectionSimulationGate::MidStep {
        return;
    }
    let defer_until_post_update = world.contains_resource::<DeferProjectionUntilPostUpdate>();
    let authorized = authorized_projection_clients(world);
    world.resource_scope(|world, mut authority: Mut<ProjectionAuthority>| {
        prune_stale_projection_connections(world, &mut authority, &authorized);
        if gate == ProjectionSimulationGate::Faulted {
            authority.deferred_fixed_steps = 0;
            disconnect_faulted_projection_connections(world, &mut authority);
            return;
        }
        if defer_until_post_update {
            // 只记录最新完整固定步，绝不按 FixedPostUpdate 时的旧 AOI/授权入队数据。
            authority.deferred_fixed_steps = authority.deferred_fixed_steps.saturating_add(1);
            return;
        }
        bind_authorized_projection_clients(world, &mut authority, &authorized);
        let clients: Vec<Entity> = authority.connections.keys().copied().collect();
        flush_projection_outbound(world, &mut authority, clients);
    });
}

/// 不依赖固定步的授权/重同步即时刷新。
///
/// 固定步 tick 仍负责常规投影推进；但授权撤回、所有权/订阅变化或服务器侧
/// 重同步请求在 PostUpdate 出现时，即使本帧没有固定步推进，也要在下一次
/// Replicon 发送前刷新目录/数据帧并及时清理失去授权的连接。正常暂停仍可撤回
/// 授权；故障半步或进行中的半步绝不发布，并断开/隔离故障连接。
///
/// 插入 [`DeferProjectionUntilPostUpdate`] 后，本系统同时负责把同帧多个固定步
/// 合并为一次最新完整步发布；没有新固定步时仍按授权/重同步脏标记发布撤权刷新。
fn flush_projection_authorization_changes(world: &mut World) {
    let gate = projection_simulation_gate(world);
    if gate == ProjectionSimulationGate::MidStep {
        return;
    }
    let defer_until_post_update = world.contains_resource::<DeferProjectionUntilPostUpdate>();
    let authorized = authorized_projection_clients(world);
    world.resource_scope(|world, mut authority: Mut<ProjectionAuthority>| {
        prune_stale_projection_connections(world, &mut authority, &authorized);
        if gate == ProjectionSimulationGate::Faulted {
            authority.deferred_fixed_steps = 0;
            disconnect_faulted_projection_connections(world, &mut authority);
            return;
        }
        bind_authorized_projection_clients(world, &mut authority, &authorized);
        let publish_deferred_fixed_step = if defer_until_post_update {
            let pending = authority.deferred_fixed_steps > 0;
            // 合并同帧所有固定步：只发布一次最新完整世界状态与最新权威 tick。
            authority.deferred_fixed_steps = 0;
            pending
        } else {
            false
        };
        let clients: Vec<Entity> = if publish_deferred_fixed_step {
            authority.connections.keys().copied().collect()
        } else {
            authority
                .connections
                .iter()
                .filter(|(_, conn)| {
                    conn.authorization_dirty || conn.resync_requested || conn.rebuild_required
                })
                .map(|(client, _)| *client)
                .collect()
        };
        flush_projection_outbound(world, &mut authority, clients);
    });
}

fn retain_bounded_sample(samples: &mut VecDeque<ProjectionSample>, sample: ProjectionSample) {
    // 同一 tick 的刷新/撤权替换合并为最新完整状态，不重复追加旧代次样本。
    if let Some(existing) = samples
        .iter_mut()
        .find(|existing| existing.tick == sample.tick)
    {
        *existing = sample;
        return;
    }
    samples.push_back(sample);
    while samples.len() > MAX_PROJECTION_SAMPLES_PER_FRAME {
        samples.pop_front();
    }
}

fn receive_projection_downstream(
    mut incoming: MessageReader<ProjectionDownstream>,
    mut outgoing: MessageWriter<ProjectionUpstream>,
    mut samples: MessageWriter<ProjectionSample>,
    mut client: ResMut<ProjectionClient>,
    client_state: Res<State<ClientState>>,
) {
    let mut bounded_samples = VecDeque::new();
    for message in incoming.read() {
        if !matches!(client_state.get(), ClientState::Connected) {
            continue;
        }
        let (upstream, sample) = client.handle_downstream(&message);
        if let Some(upstream) = upstream {
            outgoing.write(upstream);
        }
        if let Some(sample) = sample {
            retain_bounded_sample(&mut bounded_samples, sample);
        }
    }
    for sample in bounded_samples {
        samples.write(sample);
    }
}

fn disconnect_projection_client(mut client: ResMut<ProjectionClient>) {
    client.disconnect();
}

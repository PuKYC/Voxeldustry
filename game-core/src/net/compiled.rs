//! API4 编译模拟的显式网络装配（M5/M6）。
//!
//! 本模块只提供显式 opt-in 的服务器 / 副本装配，复用引擎的
//! [`ProjectionServerPlugin`] / [`ProjectionClientPlugin`]、字段桥与远端投影表现，
//! 不安装旧 [`CoreNetSharedPlugin`] / `RuleRoom`，也不注册任何原始隐私组件的静态
//! 复制：
//!
//! - 服务器从宿主维护的 [`CompiledServerScope`]（真实授权范围）与服务器侧可信
//!   [`NetworkPlayer`] 连接实体映射派生订阅与 owner；客户端消息不参与授权；
//! - 显式启用 [`CompiledNetServerPlugin::with_aoi_filter`] 时，再与真实
//!   [`AoIManager::get_visible_targets`] 求交集：AOI 只收紧权限，绝不自动扩大
//!   scope；缺 AOI、观察者移除、重复归属或失权立即清空；
//! - 同一连接被多个 `NetworkPlayer` 指向、实体缺失 / 重复、授权缺失或转移时，
//!   先撤销旧 owner / 订阅，再授予新授权；无固定步的帧也会在
//!   [`ProjectionPublish`] 之前同步并同帧发布撤权；
//! - `ExactHealth` / `InventoryContents` / `StealthDetail` 等原始隐私组件不进入
//!   Replicon 静态复制，只经编译字段投影发送；
//! - 副本只安装投影客户端、远端投影表现与字段发布，不安装规则运行时；
//!   两端都在协议哈希中绑定同一份 API4 `CompiledSimulation` 身份。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use bevy::prelude::*;
use bevy_replicon::prelude::*;
use game_engine::{
    aoi::{AoIManager, AoiObserver},
    bridge::FieldFrameSlot,
    definition::{
        views::{
            ConvertOp, FrozenViews, ReplicationEncoding, ReplicationMode, SampleMethod,
            ViewValueType,
        },
        Audience, CompiledSimulation, ValueType,
    },
    dynamic::DynamicWorld,
    identity::StableEntityId,
    input::ReadOnlySession,
    net::{
        DeferProjectionUntilPostUpdate, NetworkPlayer, ProjectionAuthority, ProjectionClientPlugin,
        ProjectionNetConfig, ProjectionPublish, ProjectionReplicaRole, ProjectionServerPlugin,
    },
    presentation::field_samples::FieldSampleConfig,
    projection::ObserverId,
    simulation::SimulationState,
};

use crate::presentation::{
    field_publish::install_field_publish,
    remote_projection::{RemoteProjectionPlugin, DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS},
};
use crate::rules::{PreparedRules, RuleFault, RuleSaveSession, RuleTick, SimulationRole};
use crate::simulation_rules::CompiledSurvivalHost;

use super::{
    CoreNetClientPlugin, CoreNetServerAoiPlugin, CoreNetServerPlugin, CoreNetSharedPlugin,
};

/// 编译 API4 服务器使用的真实授权范围（仅服务器宿主可写）。
///
/// 每个实体登记允许订阅它的可信连接实体；owner 由实体上的唯一
/// [`NetworkPlayer`] 派生，且必须同时位于该实体的已授权连接集合中。客户端消息
/// 不会写入此资源。连接消失、实体缺失/重复、scope 移除或重复 `NetworkPlayer`
/// 使授权不再成立时，同步系统先撤销旧订阅/owner，再应用新授权。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledServerScope {
    granted: BTreeMap<u64, BTreeSet<Entity>>,
}

impl CompiledServerScope {
    /// 新建空授权范围。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 允许指定连接订阅实体；返回是否为新授权。
    pub fn allow(&mut self, entity: StableEntityId, client: Entity) -> bool {
        self.granted.entry(entity.0).or_default().insert(client)
    }

    /// 撤销指定连接对实体的订阅授权；返回是否移除了既有授权。
    pub fn revoke(&mut self, entity: StableEntityId, client: Entity) -> bool {
        let removed = self
            .granted
            .get_mut(&entity.0)
            .is_some_and(|clients| clients.remove(&client));
        if self.granted.get(&entity.0).is_some_and(BTreeSet::is_empty) {
            self.granted.remove(&entity.0);
        }
        removed
    }

    /// 清空实体的全部订阅授权；同步时先撤旧再移除投影。
    pub fn clear(&mut self, entity: StableEntityId) -> bool {
        self.granted.remove(&entity.0).is_some()
    }

    /// 用给定连接集合整体替换实体的订阅授权。
    pub fn replace(&mut self, entity: StableEntityId, clients: impl IntoIterator<Item = Entity>) {
        let clients: BTreeSet<Entity> = clients.into_iter().collect();
        if clients.is_empty() {
            self.granted.remove(&entity.0);
        } else {
            self.granted.insert(entity.0, clients);
        }
    }

    /// 查询实体当前登记的授权连接。
    #[must_use]
    pub fn granted(&self, entity: StableEntityId) -> Option<&BTreeSet<Entity>> {
        self.granted.get(&entity.0)
    }

    /// 指定连接是否已获得该实体的订阅授权。
    #[must_use]
    pub fn contains(&self, entity: StableEntityId, client: Entity) -> bool {
        self.granted
            .get(&entity.0)
            .is_some_and(|clients| clients.contains(&client))
    }

    /// 是否没有任何授权条目。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.granted.is_empty()
    }
}

/// 显式 API4 服务器网络装配插件。
///
/// 安装前必须已经通过 `game_engine::simulation::install` 或等价 API4 运行时
/// 绑定 `compiled` 与当前 `World`，并安装 `RepliconPlugins`（`ProtocolCheck`）。
/// 拒绝旧 `CoreNet*` / `RuleRoom` / 旧规则执行器混用；不注册任何静态原始隐私
/// 组件复制。
pub struct CompiledNetServerPlugin {
    compiled: CompiledSimulation,
    dynamic: DynamicWorld,
    config: ProjectionNetConfig,
    aoi_filter: bool,
}

impl CompiledNetServerPlugin {
    /// 使用默认投影网络预算创建服务器插件。
    #[must_use]
    pub fn new(compiled: CompiledSimulation, dynamic: DynamicWorld) -> Self {
        Self::with_config(compiled, dynamic, ProjectionNetConfig::default())
    }

    /// 使用显式投影网络预算创建服务器插件。
    #[must_use]
    pub fn with_config(
        compiled: CompiledSimulation,
        dynamic: DynamicWorld,
        config: ProjectionNetConfig,
    ) -> Self {
        Self {
            compiled,
            dynamic,
            config,
            aoi_filter: false,
        }
    }

    /// 显式启用真实 AOI 交集筛选（默认关闭，无空间手动授予语义不变）。
    ///
    /// 启用后，订阅还必须命中连接观察者（由唯一 `NetworkPlayer` 映射，未绑定
    /// 时可退化为连接实体自身）的 [`AoIManager::get_visible_targets`]；缺失
    /// `AoIManager`、观察者失效或重复归属会立即清空相应授权。AOI 永远不会扩大
    /// [`CompiledServerScope`] 的授权范围。
    #[must_use]
    pub fn with_aoi_filter(mut self) -> Self {
        self.aoi_filter = true;
        self
    }
}

impl Plugin for CompiledNetServerPlugin {
    fn build(&self, app: &mut App) {
        preflight_common(app, &self.compiled, SimulationRole::ServerAuthority);
        {
            let world = app.world();
            assert!(
                !world.contains_resource::<ProjectionAuthority>(),
                "投影权威只能安装一次"
            );
            assert!(
                !world.contains_resource::<ProjectionReplicaRole>(),
                "服务器装配不能与投影副本共存"
            );
            assert!(
                !world
                    .contains_resource::<crate::presentation::remote_projection::RemoteProjection>(
                    ),
                "服务器不能安装远端投影表现"
            );
            assert!(
                !world.contains_resource::<crate::presentation::FieldPublishTarget>(),
                "服务器不发布客户端字段帧"
            );
            assert!(
                DynamicWorld::has_binding(world),
                "CompiledNetServerPlugin 需要已绑定的 DynamicWorld"
            );
            self.dynamic
                .read_only(world)
                .expect("CompiledNetServerPlugin 需要与当前 World 一致的 DynamicWorld");
        }
        let _ = DynamicWorld::bind_compiled(app.world_mut(), &self.compiled)
            .expect("CompiledNetServerPlugin 需要与 CompiledSimulation 一致的定义/原生签名绑定");

        install_compiled_fixed_step_lock(app);
        bind_compiled_simulation_protocol(app, &self.compiled);
        app.insert_resource(SimulationRole::ServerAuthority)
            .insert_resource(CompiledServerAoiFilter(self.aoi_filter));
        if self.aoi_filter {
            // AOI 可见集在 Update 的 AoiSystems（PartitionSystems 之后）刷新；固定步阶段
            // 不得先按旧 AOI 入队数据，统一延后到 PostUpdate 授权同步后发布。
            app.insert_resource(DeferProjectionUntilPostUpdate);
        }
        app.add_plugins(ProjectionServerPlugin::with_config(
            self.compiled.clone(),
            self.dynamic.clone(),
            self.config,
        ))
        .init_resource::<CompiledServerScope>()
        .init_resource::<AppliedCompiledServerAuthorization>()
        .add_systems(
            PostUpdate,
            sync_compiled_server_authorization
                .in_set(CompiledAuthorizationSync)
                .before(ProjectionPublish),
        );
        if !self.aoi_filter {
            app.add_systems(
                FixedPostUpdate,
                sync_compiled_server_authorization
                    .in_set(CompiledAuthorizationSync)
                    .before(ProjectionPublish),
            );
        }
    }
}

/// 显式 API4 副本网络装配插件。
///
/// 副本只安装 [`ProjectionClientPlugin`]、[`RemoteProjectionPlugin`] 与字段发布，
/// 接受宿主提供的 [`FieldFrameSlot`]（通常来自 `ClientBridge`）。插件拒绝旧
/// `CoreNet*` / `RuleRoom` 与任何已安装的规则运行时，副本不运行规则。
pub struct CompiledNetReplicaPlugin {
    compiled: CompiledSimulation,
    field_slot: FieldFrameSlot,
    config: ProjectionNetConfig,
    sample_config: FieldSampleConfig,
    interpolation_delay_ticks: u64,
}

impl CompiledNetReplicaPlugin {
    /// 使用默认网络/采样配置创建副本插件。
    #[must_use]
    pub fn new(compiled: CompiledSimulation, field_slot: FieldFrameSlot) -> Self {
        Self::with_config(
            compiled,
            field_slot,
            ProjectionNetConfig::default(),
            FieldSampleConfig::default(),
            DEFAULT_SERVER_INTERPOLATION_DELAY_TICKS,
        )
    }

    /// 使用显式配置创建副本插件。
    #[must_use]
    pub fn with_config(
        compiled: CompiledSimulation,
        field_slot: FieldFrameSlot,
        config: ProjectionNetConfig,
        sample_config: FieldSampleConfig,
        interpolation_delay_ticks: u64,
    ) -> Self {
        Self {
            compiled,
            field_slot,
            config,
            sample_config,
            interpolation_delay_ticks,
        }
    }
}

impl Plugin for CompiledNetReplicaPlugin {
    fn build(&self, app: &mut App) {
        preflight_common(app, &self.compiled, SimulationRole::ClientReplica);
        {
            let world = app.world();
            assert!(
                !world.contains_resource::<ProjectionAuthority>(),
                "副本不得安装投影权威"
            );
            assert!(
                !world.contains_resource::<ProjectionReplicaRole>(),
                "投影客户端插件只能安装一次"
            );
            assert!(
                !world.contains_resource::<SimulationState>(),
                "副本不得安装或运行 API4 规则运行时"
            );
            assert!(
                !app.is_plugin_added::<game_engine::sim::EngineSetPlugin>(),
                "副本不得安装规则调度插件"
            );
        }

        install_compiled_fixed_step_lock(app);
        bind_compiled_simulation_protocol(app, &self.compiled);
        app.add_plugins((
            ProjectionClientPlugin::with_config(self.config),
            RemoteProjectionPlugin::with_config(self.sample_config, self.interpolation_delay_ticks),
        ));
        install_field_publish(app, self.field_slot.clone());
        app.insert_resource(SimulationRole::ClientReplica)
            .add_systems(First, guard_compiled_replica_without_rules)
            .add_systems(PreUpdate, guard_compiled_replica_without_rules);
    }
}

fn preflight_common(app: &App, compiled: &CompiledSimulation, expected: SimulationRole) {
    assert!(
        !app.is_plugin_added::<CoreNetSharedPlugin>()
            && !app.is_plugin_added::<CoreNetServerPlugin>()
            && !app.is_plugin_added::<CoreNetClientPlugin>()
            && !app.is_plugin_added::<CoreNetServerAoiPlugin>()
            && !app.is_plugin_added::<game_engine::net::AoiReplicationBridgePlugin>(),
        "编译 API4 网络装配拒绝与旧 CoreNetSharedPlugin/CoreNet*Plugin/旧 Replicated AOI 宿主混用"
    );
    let world = app.world();
    assert!(
        !world.contains_resource::<ReadOnlySession>(),
        "只读会话不能安装编译 API4 网络装配"
    );
    assert!(
        !world.contains_resource::<RuleTick>()
            && !world.contains_resource::<RuleFault>()
            && !world.contains_resource::<RuleSaveSession>()
            && !world.contains_resource::<PreparedRules>(),
        "编译 API4 网络装配拒绝与旧 RuleRoom/旧规则执行器混用"
    );
    let role = world
        .get_resource::<SimulationRole>()
        .copied()
        .unwrap_or_default();
    assert!(
        role == SimulationRole::OfflineAuthority || role == expected,
        "编译 API4 网络装配要求未设置或预设角色 {expected:?}，拒绝角色 {role:?}"
    );
    if let Some(host) = world.get_resource::<CompiledSurvivalHost>() {
        assert_eq!(
            host.simulation().simulation_identity_bytes(),
            compiled.simulation_identity_bytes(),
            "CompiledSurvivalHost 与网络装配的 API4 模拟身份不一致"
        );
        assert_eq!(
            host.simulation().views(),
            compiled.views(),
            "CompiledSurvivalHost 与网络装配的 API4 视图不一致"
        );
    }
    assert!(
        world.contains_resource::<ProtocolHasher>(),
        "编译 API4 网络插件必须在 RepliconPlugins 之后安装"
    );
    assert_eq!(
        world.get_resource::<AuthMethod>().copied(),
        Some(AuthMethod::ProtocolCheck),
        "编译 API4 网络要求 Replicon AuthMethod::ProtocolCheck"
    );
    let step = world
        .get_resource::<Time<Fixed>>()
        .expect("编译 API4 网络需要 Time<Fixed> 固定步时钟")
        .timestep();
    assert!(!step.is_zero(), "编译 API4 网络要求非零固定步长");
}

fn push_view_str(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u64).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn push_view_audience(out: &mut Vec<u8>, audience: Audience) {
    out.push(match audience {
        Audience::ServerOnly => 0,
        Audience::Owner => 1,
        Audience::Subscribers => 2,
    });
}

fn push_view_type(out: &mut Vec<u8>, value_type: ValueType) {
    out.push(match value_type {
        ValueType::I32 => 0,
        ValueType::Bool => 1,
        ValueType::StableEntityId => 2,
    });
}

fn view_identity_bytes(views: &FrozenViews) -> Vec<u8> {
    let mut out = Vec::new();
    for view in views.views() {
        push_view_str(&mut out, &view.component);
        match &view.replication {
            None => out.push(0),
            Some(replication) => {
                out.push(1);
                out.push(match replication.mode {
                    ReplicationMode::OnChange => 0,
                });
                out.push(match replication.encoding {
                    ReplicationEncoding::Delta => 0,
                });
                out.extend_from_slice(&(replication.fields.len() as u64).to_le_bytes());
                for field in &replication.fields {
                    push_view_str(&mut out, &field.name);
                    push_view_type(&mut out, field.value_type);
                    push_view_audience(&mut out, field.audience);
                }
            }
        }
        match &view.presentation {
            None => out.push(0),
            Some(presentation) => {
                out.push(1);
                out.extend_from_slice(&(presentation.fields.len() as u64).to_le_bytes());
                for field in &presentation.fields {
                    push_view_str(&mut out, &field.source);
                    push_view_str(&mut out, &field.alias);
                    push_view_type(&mut out, field.source_type);
                    out.push(match field.display_type {
                        ViewValueType::F32 => 0,
                    });
                    push_view_audience(&mut out, field.audience);
                    match field.convert {
                        ConvertOp::ScaleF32 { factor } => {
                            out.push(0);
                            out.extend_from_slice(&factor.to_bits().to_le_bytes());
                        }
                    }
                    out.push(match field.sample {
                        SampleMethod::Linear => 0,
                        SampleMethod::Step => 1,
                    });
                }
            }
        }
    }
    out
}

#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
struct CompiledNegotiatedFixedStep(Duration);

fn lock_compiled_fixed_step(
    negotiated: Res<CompiledNegotiatedFixedStep>,
    mut fixed: ResMut<Time<Fixed>>,
) {
    if fixed.timestep() != negotiated.0 {
        warn!(
            "Restoring compiled network fixed timestep to negotiated {:?}",
            negotiated.0
        );
        fixed.set_timestep(negotiated.0);
    }
}

fn install_compiled_fixed_step_lock(app: &mut App) {
    let step = app
        .world()
        .get_resource::<Time<Fixed>>()
        .expect("编译 API4 网络需要 Time<Fixed> 固定步时钟")
        .timestep();
    app.insert_resource(CompiledNegotiatedFixedStep(step))
        .add_systems(First, lock_compiled_fixed_step)
        .add_systems(PreUpdate, lock_compiled_fixed_step)
        .add_systems(FixedPreUpdate, lock_compiled_fixed_step);
}

fn bind_compiled_simulation_protocol(app: &mut App, compiled: &CompiledSimulation) {
    let step = app
        .world()
        .get_resource::<Time<Fixed>>()
        .expect("编译 API4 网络需要 Time<Fixed> 固定步时钟")
        .timestep();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&compiled.simulation_identity_bytes());
    hasher.update(&view_identity_bytes(compiled.views()));
    let identity = *hasher.finalize().as_bytes();
    app.world_mut()
        .resource_mut::<ProtocolHasher>()
        .add_custom((
            "compiled-api4-simulation-v1",
            identity,
            step.as_secs(),
            step.subsec_nanos(),
        ));
}

fn guard_compiled_replica_without_rules(
    simulation: Option<Res<SimulationState>>,
    legacy: Option<Res<RuleTick>>,
) {
    assert!(
        simulation.is_none() && legacy.is_none(),
        "编译 API4 副本不得运行规则运行时"
    );
}

/// 编译 API4 服务端授权同步系统集合。
///
/// 运动复制等依赖已生效订阅的系统应在该集合之后、`ServerSystems::Send` 之前运行。
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct CompiledAuthorizationSync;

#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CompiledServerAoiFilter(bool);

#[derive(Resource, Default)]
struct AppliedCompiledServerAuthorization {
    subscriptions: BTreeMap<u64, BTreeMap<Entity, ObserverId>>,
    owners: BTreeMap<u64, (Entity, ObserverId)>,
}

/// 按已生效的服务端授权订阅与当前仍匹配的观察者判断客户端是否订阅实体。
///
/// 供运动复制等发布前系统复用；尚未同步、撤销、失权或观察者已变更时返回 `false`。
pub(super) fn client_subscribed(world: &World, client: Entity, stable: StableEntityId) -> bool {
    let Some(applied) = world.get_resource::<AppliedCompiledServerAuthorization>() else {
        return false;
    };
    let Some(observer) = world
        .get_resource::<ProjectionAuthority>()
        .and_then(|authority| authority.observer_for(client))
    else {
        return false;
    };
    applied
        .subscriptions
        .get(&stable.0)
        .is_some_and(|clients| clients.get(&client) == Some(&observer))
}

/// 从真实授权范围与可信服务器 `NetworkPlayer` 派生订阅/owner。
///
/// 先撤销所有不再成立或即将转移的旧 owner 与订阅，再应用新授权；启用 AOI 筛选
/// 时再与真实 `AoIManager::get_visible_targets` 求交集。即使本帧没有固定步也会在
/// [`ProjectionPublish`] 前运行。
fn sync_compiled_server_authorization(world: &mut World) {
    let authority_active = world.get_resource::<SimulationRole>().copied()
        == Some(SimulationRole::ServerAuthority)
        && !world.contains_resource::<ReadOnlySession>();
    let authorized: BTreeSet<Entity> = {
        let mut query =
            world.query_filtered::<Entity, (With<ConnectedClient>, With<AuthorizedClient>)>();
        query.iter(world).collect()
    };

    let mut live: BTreeMap<u64, Option<Entity>> = BTreeMap::new();
    let mut player_clients: BTreeMap<Entity, Entity> = BTreeMap::new();
    let mut player_bindings: BTreeMap<Entity, Option<Entity>> = BTreeMap::new();
    let mut claims: BTreeMap<Entity, usize> = BTreeMap::new();
    {
        let mut query = world.query::<(Entity, Option<&StableEntityId>, Option<&NetworkPlayer>)>();
        for (entity, stable, player) in query.iter(world) {
            if let Some(stable) = stable.filter(|stable| stable.0 != 0) {
                live.entry(stable.0)
                    .and_modify(|existing| *existing = None)
                    .or_insert(Some(entity));
            }
            if let Some(player) = player {
                player_clients.insert(entity, player.client);
                *claims.entry(player.client).or_default() += 1;
                player_bindings
                    .entry(player.client)
                    .and_modify(|binding| *binding = None)
                    .or_insert(Some(entity));
            }
        }
    }

    let aoi_filter = world
        .get_resource::<CompiledServerAoiFilter>()
        .is_some_and(|mode| mode.0);
    // AOI 只收紧授权：缺失 AoIManager、观察者本体缺 AoiObserver/失效/移除或
    // 重复归属均为空可见集；已授权的唯一观察者自身可在 scope 中保持可见。
    let aoi_visible: Option<BTreeMap<Entity, BTreeSet<Entity>>> = if aoi_filter {
        let manager = world.get_resource::<AoIManager>();
        let mut visible: BTreeMap<Entity, BTreeSet<Entity>> = BTreeMap::new();
        for &client in &authorized {
            let observer = match player_bindings.get(&client) {
                Some(Some(entity)) if world.get::<AoiObserver>(*entity).is_some() => Some(*entity),
                Some(Some(_)) | Some(None) => None,
                None if world.get::<AoiObserver>(client).is_some() => Some(client),
                None => None,
            };
            let mut targets = BTreeSet::new();
            if let Some(observer) = observer {
                if let Some(targets_slice) =
                    manager.and_then(|manager| manager.get_visible_targets(observer))
                {
                    targets.extend(targets_slice.iter().copied());
                    // 显式允许已授权的唯一观察者自身留在 scope 内。
                    targets.insert(observer);
                }
            }
            visible.insert(client, targets);
        }
        Some(visible)
    } else {
        None
    };

    let mut desired_subscriptions: BTreeMap<u64, BTreeSet<Entity>> = BTreeMap::new();
    let mut desired_owners: BTreeMap<u64, Entity> = BTreeMap::new();
    if authority_active {
        if let Some(scope) = world.get_resource::<CompiledServerScope>() {
            for (&stable_key, granted) in &scope.granted {
                let Some(Some(entity)) = live.get(&stable_key) else {
                    continue;
                };
                let subscribers: BTreeSet<Entity> = granted
                    .iter()
                    .copied()
                    .filter(|client| authorized.contains(client))
                    .filter(|client| {
                        aoi_visible.as_ref().is_none_or(|visible| {
                            visible
                                .get(client)
                                .is_some_and(|targets| targets.contains(entity))
                        })
                    })
                    .collect();
                if subscribers.is_empty() {
                    continue;
                }
                let owner = player_clients.get(entity).copied().filter(|client| {
                    authorized.contains(client)
                        && claims.get(client) == Some(&1)
                        && subscribers.contains(client)
                });
                if let Some(owner) = owner {
                    desired_owners.insert(stable_key, owner);
                }
                desired_subscriptions.insert(stable_key, subscribers);
            }
        }
    }

    world.resource_scope(|world, mut authority: Mut<ProjectionAuthority>| {
        world.resource_scope(
            |_world, mut applied: Mut<AppliedCompiledServerAuthorization>| {
                // 阶段一：先撤旧 owner；缺失、重复、转移或失效连接都不能保留旧权限。
                let old_owners: Vec<(u64, Entity, ObserverId)> = applied
                    .owners
                    .iter()
                    .map(|(&stable, &(client, observer))| (stable, client, observer))
                    .collect();
                for (stable_key, old_client, old_observer) in old_owners {
                    let keep = desired_owners.get(&stable_key).copied() == Some(old_client)
                        && authority.observer_for(old_client) == Some(old_observer);
                    if keep {
                        continue;
                    }
                    authority.set_owner(StableEntityId(stable_key), None);
                    applied.owners.remove(&stable_key);
                }

                // 阶段一：先撤销不再需要或观察者/连接已变化的旧订阅。
                let old_subscriptions: Vec<(u64, Vec<(Entity, ObserverId)>)> = applied
                    .subscriptions
                    .iter()
                    .map(|(&stable, clients)| {
                        (stable, clients.iter().map(|(&c, &o)| (c, o)).collect())
                    })
                    .collect();
                for (stable_key, clients) in old_subscriptions {
                    let stable = StableEntityId(stable_key);
                    for (client, old_observer) in clients {
                        let keep = desired_subscriptions
                            .get(&stable_key)
                            .is_some_and(|desired| desired.contains(&client))
                            && authority.observer_for(client) == Some(old_observer);
                        if keep {
                            continue;
                        }
                        if authority.observer_for(client) == Some(old_observer) {
                            authority.unsubscribe_client(client, stable);
                        }
                        if let Some(tracked) = applied.subscriptions.get_mut(&stable_key) {
                            tracked.remove(&client);
                        }
                    }
                    if applied
                        .subscriptions
                        .get(&stable_key)
                        .is_some_and(|tracked| tracked.is_empty())
                    {
                        applied.subscriptions.remove(&stable_key);
                    }
                }

                // 阶段二：建立新订阅，再授予唯一可信 owner。
                for (&stable_key, desired_clients) in &desired_subscriptions {
                    let stable = StableEntityId(stable_key);
                    let tracked = applied.subscriptions.entry(stable_key).or_default();
                    for &client in desired_clients {
                        let Some(observer) = authority.observer_for(client) else {
                            continue;
                        };
                        if tracked.get(&client) == Some(&observer) {
                            continue;
                        }
                        tracked.remove(&client);
                        if authority.subscribe_client(client, stable) {
                            tracked.insert(client, observer);
                        }
                    }
                }
                applied
                    .subscriptions
                    .retain(|_, tracked| !tracked.is_empty());

                for (&stable_key, &owner) in &desired_owners {
                    let Some(observer) = authority.observer_for(owner) else {
                        continue;
                    };
                    let already =
                        applied.owners.get(&stable_key).copied().is_some_and(
                            |(client, tracked)| client == owner && tracked == observer,
                        );
                    if already {
                        continue;
                    }
                    let stable = StableEntityId(stable_key);
                    if applied.owners.remove(&stable_key).is_some() {
                        authority.set_owner(stable, None);
                    }
                    let subscribed = applied
                        .subscriptions
                        .get(&stable_key)
                        .is_some_and(|clients| clients.get(&owner) == Some(&observer));
                    if subscribed && authority.set_owner(stable, Some(owner)) {
                        applied.owners.insert(stable_key, (owner, observer));
                    }
                }
            },
        );
    });
}

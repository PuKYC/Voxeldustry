//! API4 编译房间的可选新版运动网络装配（M5-7）。
//!
//! 本模块必须与已安装的 [`CompiledNetServerPlugin`] / [`CompiledNetReplicaPlugin`]
//! 成对使用，只复用既有输入校验、ack、快照捕获、玩家绑定和预测系统；协议只注册
//! 运动必需的 `StableEntityId` / `AuthoritativeSnapshot` / `OwnerInputAck` 与
//! `ClientInput`，不安装 [`CoreNetSharedPlugin`]，也不注册任何旧玩法/隐私组件。
//!
//! - 服务器输入与捕获受 [`SimulationRole::ServerAuthority`]、只读会话、故障和
//!   暂停门控；客户端只绑定、发送输入并采样权威快照；
//! - 服务器运动实体复制在 `PostUpdate` 的 [`CompiledAuthorizationSync`] 之后、
//!   `ServerSystems::Send` 之前按 [`client_subscribed`] 的已生效订阅求交集
//!   （含显式 [`CompiledServerScope`](super::compiled::CompiledServerScope) 与启用的
//!   AOI 授权），未授权或故障时撤权；
//! - 安装 [`CompiledMotionServerPlugin`] 会初始化 [`Incoming`] 并在存在
//!   `ActorSpawnQueue` 时安装 `net::player` 的准入系统，使
//!   [`queue_streamed_player`](super::queue_streamed_player) 可在新版房间使用。

use bevy::prelude::*;
use bevy_replicon::{
    prelude::*,
    server::visibility::{
        client_visibility::ClientVisibility, filters_mask::FilterBit, registry::FilterRegistry,
    },
    shared::replication::{registry::ReplicationRegistry, visibility::ScopeLifetime},
};
use game_engine::{
    identity::StableEntityId,
    input::{InputSet, ReadOnlySession, SimulationTick},
    net::{NetworkPlayer, ProjectionAuthority, ProjectionReplicaRole},
    simulation::SimulationState,
};

use crate::{
    gameplay::GameplaySet,
    prediction::NetPredictionPlugin,
    presentation::remote::RemotePresentationPlugin,
    rules::{RuleFault, RuleSaveSession, RuleTick, SimulationRole},
    world::actor::ActorSpawnQueue,
};

use super::compiled::{
    client_subscribed, CompiledAuthorizationSync, CompiledNetReplicaPlugin, CompiledNetServerPlugin,
};
use super::{
    attach_local_actor, bind_local, capture, consume_inputs, disconnect, receive_inputs,
    send_input, AckRecipient, AuthoritativeSnapshot, BindLocalPlayerSet, ClientInput,
    CoreNetClientPlugin, CoreNetServerAoiPlugin, CoreNetServerPlugin, CoreNetSharedPlugin,
    Incoming, OwnerInputAck, ServerInputStats,
};

/// 显式可选的 API4 新版运动服务器插件。
///
/// 必须在 [`CompiledNetServerPlugin`] 之后安装且只安装一次；拒绝旧
/// `CoreNet*Plugin`、旧规则执行器资源及与副本/其它运动角色混用。
pub struct CompiledMotionServerPlugin;

impl Plugin for CompiledMotionServerPlugin {
    fn build(&self, app: &mut App) {
        preflight_server(app);
        bind_motion_protocol(app);
        register_motion_protocol(app);
        app.init_resource::<SimulationTick>()
            .init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .init_resource::<CompiledMotionVisibilityBit>()
            .add_visibility_filter::<AckRecipient>()
            .add_observer(hide_new_motion_entity)
            .add_observer(hide_motion_for_new_client)
            .add_systems(
                PreUpdate,
                receive_inputs
                    .after(ServerSystems::Receive)
                    .run_if(compiled_authority_active),
            )
            .add_systems(
                FixedPreUpdate,
                consume_inputs
                    .after(InputSet::Availability)
                    .before(InputSet::Apply)
                    .run_if(compiled_authority_active)
                    .run_if(crate::simulation_rules::gate::healthy),
            )
            .add_systems(
                FixedUpdate,
                crate::prediction::move_controlled_player::<With<NetworkPlayer>>
                    .in_set(GameplaySet::Motion)
                    .run_if(not(resource_exists::<ActorSpawnQueue>))
                    .run_if(compiled_authority_active)
                    .run_if(crate::simulation_rules::gate::healthy),
            )
            .add_systems(
                PostUpdate,
                apply_compiled_motion_visibility
                    .after(CompiledAuthorizationSync)
                    .before(ServerSystems::Send),
            );
        #[cfg(feature = "physics")]
        if app.world().contains_resource::<ActorSpawnQueue>() {
            super::player::install(app);
        }
        let capture = capture
            .run_if(compiled_authority_active)
            .run_if(crate::simulation_rules::gate::healthy)
            .run_if(not_mid_step);
        #[cfg(feature = "physics")]
        let capture = capture.after(crate::gameplay::physics_player::PhysicsPlayerOutput);
        app.add_systems(FixedPostUpdate, capture);
    }
}

/// 显式可选的 API4 新版运动副本插件。
///
/// 必须在 [`CompiledNetReplicaPlugin`] 之后安装且只安装一次；只安装远端表现、
/// 本地绑定与预测，不安装规则运行时，拒绝旧 `CoreNet*Plugin` 与服务器角色。
pub struct CompiledMotionReplicaPlugin;

impl Plugin for CompiledMotionReplicaPlugin {
    fn build(&self, app: &mut App) {
        preflight_replica(app);
        bind_motion_protocol(app);
        register_motion_protocol(app);
        app.init_resource::<SimulationTick>()
            .add_plugins((NetPredictionPlugin, RemotePresentationPlugin))
            .configure_sets(PreUpdate, BindLocalPlayerSet.after(ClientSystems::Receive))
            .add_systems(PreUpdate, bind_local.in_set(BindLocalPlayerSet))
            .add_systems(PreUpdate, attach_local_actor.after(BindLocalPlayerSet))
            .add_systems(
                OnExit(ClientState::Connected),
                disconnect.before(ClientSystems::Reset),
            )
            .add_systems(
                FixedPreUpdate,
                send_input
                    .after(InputSet::Apply)
                    .run_if(crate::simulation_rules::gate::healthy)
                    .run_if(in_state(ClientState::Connected)),
            );
    }
}

fn preflight_reject_legacy(app: &App) {
    assert!(
        !app.is_plugin_added::<CoreNetSharedPlugin>()
            && !app.is_plugin_added::<CoreNetServerPlugin>()
            && !app.is_plugin_added::<CoreNetClientPlugin>()
            && !app.is_plugin_added::<CoreNetServerAoiPlugin>()
            && !app.is_plugin_added::<game_engine::net::AoiReplicationBridgePlugin>(),
        "编译 API4 运动装配拒绝与旧 CoreNetSharedPlugin/CoreNet*Plugin/旧 Replicated AOI 宿主混用"
    );
    let world = app.world();
    assert!(
        !world.contains_resource::<ReadOnlySession>(),
        "只读会话不能安装编译 API4 运动装配"
    );
    assert!(
        !world.contains_resource::<RuleTick>()
            && !world.contains_resource::<RuleFault>()
            && !world.contains_resource::<RuleSaveSession>(),
        "编译 API4 运动装配拒绝与旧 RuleRoom/旧规则执行器混用"
    );
    assert!(
        world.contains_resource::<ProtocolHasher>(),
        "编译 API4 运动插件必须在 RepliconPlugins 之后安装"
    );
    assert_eq!(
        world.get_resource::<AuthMethod>().copied(),
        Some(AuthMethod::ProtocolCheck),
        "编译 API4 运动网络要求 Replicon AuthMethod::ProtocolCheck"
    );
    let step = world
        .get_resource::<Time<Fixed>>()
        .expect("编译 API4 运动网络需要 Time<Fixed> 固定步时钟")
        .timestep();
    assert!(!step.is_zero(), "编译 API4 运动网络要求非零固定步长");
}

fn preflight_server(app: &App) {
    assert!(
        !app.is_plugin_added::<CompiledMotionReplicaPlugin>(),
        "运动服务器不能与运动副本插件共存"
    );
    preflight_reject_legacy(app);
    assert!(
        app.is_plugin_added::<CompiledNetServerPlugin>(),
        "CompiledMotionServerPlugin 必须安装在 CompiledNetServerPlugin 之后"
    );
    assert!(
        !app.is_plugin_added::<CompiledNetReplicaPlugin>(),
        "运动服务器不能复用编译副本装配"
    );
    let world = app.world();
    assert_eq!(
        world.get_resource::<SimulationRole>().copied(),
        Some(SimulationRole::ServerAuthority),
        "CompiledMotionServerPlugin 需要 ServerAuthority 角色"
    );
    assert!(
        !world.contains_resource::<ProjectionReplicaRole>(),
        "运动服务器不能与投影副本共存"
    );
    assert!(
        world.contains_resource::<ProjectionAuthority>(),
        "CompiledMotionServerPlugin 需要先安装 CompiledNetServerPlugin"
    );
}

fn preflight_replica(app: &App) {
    assert!(
        !app.is_plugin_added::<CompiledMotionServerPlugin>(),
        "运动副本不能与运动服务器插件共存"
    );
    preflight_reject_legacy(app);
    assert!(
        app.is_plugin_added::<CompiledNetReplicaPlugin>(),
        "CompiledMotionReplicaPlugin 必须安装在 CompiledNetReplicaPlugin 之后"
    );
    assert!(
        !app.is_plugin_added::<CompiledNetServerPlugin>(),
        "运动副本不能复用编译服务器装配"
    );
    let world = app.world();
    assert_eq!(
        world.get_resource::<SimulationRole>().copied(),
        Some(SimulationRole::ClientReplica),
        "CompiledMotionReplicaPlugin 需要 ClientReplica 角色"
    );
    assert!(
        world.contains_resource::<ProjectionReplicaRole>(),
        "CompiledMotionReplicaPlugin 需要先安装 CompiledNetReplicaPlugin"
    );
    assert!(
        !world.contains_resource::<ProjectionAuthority>(),
        "运动副本不得安装投影权威"
    );
    assert!(
        !world.contains_resource::<SimulationState>(),
        "运动副本不得安装或运行 API4 规则运行时"
    );
    assert!(
        !app.is_plugin_added::<game_engine::sim::EngineSetPlugin>(),
        "运动副本不得安装规则调度插件"
    );
}

fn bind_motion_protocol(app: &mut App) {
    app.world_mut()
        .resource_mut::<ProtocolHasher>()
        .add_custom(("compiled-motion-v1", 1u32));
}

fn register_motion_protocol(app: &mut App) {
    app.replicate::<StableEntityId>()
        .replicate::<AuthoritativeSnapshot>()
        .replicate::<OwnerInputAck>()
        .add_client_message::<ClientInput>(Channel::Ordered);
}

fn compiled_authority_active(
    role: Option<Res<SimulationRole>>,
    read_only: Option<Res<ReadOnlySession>>,
) -> bool {
    role.as_deref() == Some(&SimulationRole::ServerAuthority) && read_only.is_none()
}

fn not_mid_step(state: Option<Res<SimulationState>>) -> bool {
    state.is_none_or(|state| !state.in_step())
}

#[derive(Resource, Clone, Copy)]
struct CompiledMotionVisibilityBit(FilterBit);

impl FromWorld for CompiledMotionVisibilityBit {
    fn from_world(world: &mut World) -> Self {
        Self(
            world.resource_scope(|world, mut filters: Mut<FilterRegistry>| {
                world.resource_scope(|world, mut registry: Mut<ReplicationRegistry>| {
                    filters.register_scope::<Entity>(
                        world,
                        &mut registry,
                        ScopeLifetime::WhileVisible,
                    )
                })
            }),
        )
    }
}

/// 新运动实体在授权系统运行前先对所有客户端隐藏，避免首帧泄漏。
fn hide_new_motion_entity(
    insert: On<Insert, Replicated>,
    bit: Option<Res<CompiledMotionVisibilityBit>>,
    mut clients: Query<&mut ClientVisibility>,
) {
    let Some(bit) = bit else { return };
    for mut visibility in &mut clients {
        visibility.set(insert.entity, bit.0, false);
    }
}

/// 新客户端默认隐藏所有运动实体，等待授权同步后显式放行。
fn hide_motion_for_new_client(
    insert: On<Insert, ClientVisibility>,
    bit: Option<Res<CompiledMotionVisibilityBit>>,
    entities: Query<Entity, With<Replicated>>,
    mut clients: Query<&mut ClientVisibility>,
) {
    let Some(bit) = bit else { return };
    let Ok(mut visibility) = clients.get_mut(insert.entity) else {
        return;
    };
    for entity in &entities {
        visibility.set(entity, bit.0, false);
    }
}

/// 按已生效的 `CompiledServerScope` + 唯一 `NetworkPlayer` + AOI 订阅交集控制
/// 运动实体可见性；撤销后的隐藏必须在 `ServerSystems::Send` 前同帧生效。
fn apply_compiled_motion_visibility(world: &mut World) {
    let Some(bit) = world
        .get_resource::<CompiledMotionVisibilityBit>()
        .map(|bit| bit.0)
    else {
        return;
    };
    let authority_active = world
        .get_resource::<SimulationRole>()
        .is_some_and(|role| *role == SimulationRole::ServerAuthority)
        && !world.contains_resource::<ReadOnlySession>()
        && world
            .get_resource::<SimulationState>()
            .is_some_and(|state| state.fault().is_none() && !state.in_step());
    let entities: Vec<(Entity, Option<StableEntityId>)> = {
        let mut query =
            world.query_filtered::<(Entity, Option<&StableEntityId>), With<Replicated>>();
        query
            .iter(world)
            .map(|(entity, stable)| (entity, stable.copied()))
            .collect()
    };
    let clients: Vec<Entity> = {
        let mut query = world.query_filtered::<Entity, With<ClientVisibility>>();
        query.iter(world).collect()
    };
    for client in clients {
        let list = entities
            .iter()
            .map(|&(entity, stable)| {
                let visible = authority_active
                    && stable
                        .filter(|stable| stable.0 != 0)
                        .is_some_and(|stable| client_subscribed(world, client, stable));
                (entity, visible)
            })
            .collect::<Vec<_>>();
        let Some(mut visibility) = world.get_mut::<ClientVisibility>(client) else {
            continue;
        };
        for (entity, visible) in list {
            visibility.set(entity, bit, visible);
        }
    }
}

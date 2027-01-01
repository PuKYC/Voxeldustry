//! 新版宿主的固定步暂停/故障门控。
//!
//! 权威阶段集合与 `Actor begin_tick` 注入点统一挂在实时条件上：
//! - 固定步开始时已暂停：本步不启动，输入时钟与所有权威阶段都冻结；
//! - 步中暂停：本步已获准继续，余下阶段（含清理与物理收尾）完成后再冻结；
//! - 故障：每个阶段的动态条件立即看到故障，后续阶段同一步内即停止。
//!
//! Bevy 的 set `run_if` 每次调度最多求值一次，因此共享安装器逐集合挂条件，
//! 而不是把多个阶段放进一个带条件的匿名集合；故障检查始终读取实时状态。

use bevy::ecs::schedule::{
    BoxedCondition, ConditionWithAccess, NodeId, SystemCondition, SystemSet,
};
use bevy::ecs::system::IntoSystem;
use bevy::prelude::*;
use game_engine::actor::ActorSet;
use game_engine::input::InputSet;
use game_engine::residency::GameTickSet;
use game_engine::simulation::SimulationState;
use game_engine::voxel::VoxelSet;

use crate::gameplay::GameplaySet;

/// 门控开始/结束系统标记；图扫描必须排除这些系统，避免把 `begin_fixed`
/// （同样排在 `ActorSet::PreCollect` 之前）误挂上条件。
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AuthorityGateInternal;

/// 当前固定步内已获准继续的暂停边界。
///
/// 仅由门控的开始/结束系统写入；运行条件只读。步中暂停不会清除已经打开的
/// 本步许可，下一步开始时才按实时暂停状态重新裁决。
#[derive(Resource, Default, Debug)]
pub(crate) struct AuthorityGate {
    pre_open: bool,
    update_open: bool,
    post_open: bool,
    pre_approved: bool,
    carry_to_post: bool,
}

impl AuthorityGate {
    fn allows_paused(&self) -> bool {
        self.pre_open || self.update_open || self.post_open || self.carry_to_post
    }
}

fn no_fault(state: Option<&SimulationState>) -> bool {
    state.is_none_or(|state| state.fault().is_none())
}

fn admitted(state: Option<&SimulationState>) -> bool {
    state.is_none_or(|state| state.fault().is_none() && !state.is_paused())
}

fn phase_open(
    state: Option<&SimulationState>,
    gate: Option<&AuthorityGate>,
    open: fn(&AuthorityGate) -> bool,
) -> bool {
    if !no_fault(state) {
        return false;
    }
    let Some(state) = state else {
        return true;
    };
    if !state.is_paused() {
        return true;
    }
    state.in_step() || state.step_authorized() || gate.is_some_and(open)
}

fn pre_open(state: Option<&SimulationState>, gate: Option<&AuthorityGate>) -> bool {
    phase_open(state, gate, |gate| gate.pre_open)
}

fn fixed_open(state: Option<&SimulationState>, gate: Option<&AuthorityGate>) -> bool {
    phase_open(state, gate, |gate| gate.update_open || gate.pre_approved)
}

fn post_open_phase(state: Option<&SimulationState>, gate: Option<&AuthorityGate>) -> bool {
    phase_open(state, gate, |gate| gate.post_open || gate.carry_to_post)
}

fn pre_healthy(state: Option<Res<SimulationState>>, gate: Option<Res<AuthorityGate>>) -> bool {
    pre_open(state.as_deref(), gate.as_deref())
}

fn fixed_healthy(state: Option<Res<SimulationState>>, gate: Option<Res<AuthorityGate>>) -> bool {
    fixed_open(state.as_deref(), gate.as_deref())
}

fn post_healthy(state: Option<Res<SimulationState>>, gate: Option<Res<AuthorityGate>>) -> bool {
    post_open_phase(state.as_deref(), gate.as_deref())
}

/// 单个系统（物理收尾、Actor 输入能力、预测采样、网络输入等）的宿主门控。
pub(crate) fn healthy(
    state: Option<Res<SimulationState>>,
    gate: Option<Res<AuthorityGate>>,
) -> bool {
    let state = state.as_deref();
    if !no_fault(state) {
        return false;
    }
    let Some(state) = state else {
        return true;
    };
    if !state.is_paused() {
        return true;
    }
    state.in_step()
        || state.step_authorized()
        || gate.as_deref().is_some_and(AuthorityGate::allows_paused)
}

fn begin_pre(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let approved = admitted(state.as_deref());
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(approved);
    }
    gate.pre_open = approved;
    gate.pre_approved = approved;
    gate.update_open = false;
    gate.post_open = false;
    gate.carry_to_post = false;
}

fn begin_fixed(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let approved = no_fault(state.as_deref()) && (admitted(state.as_deref()) || gate.pre_approved);
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(approved);
    }
    gate.pre_open = false;
    gate.pre_approved = false;
    gate.update_open = approved;
    gate.post_open = approved;
    gate.carry_to_post = approved;
}

fn finish_fixed(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    gate.update_open = false;
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(false);
    }
}

fn begin_post(state: Option<Res<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    let carry = gate.carry_to_post;
    gate.pre_open = false;
    gate.pre_approved = false;
    gate.update_open = false;
    gate.carry_to_post = false;
    let healthy = admitted(state.as_deref());
    let faultless = no_fault(state.as_deref());
    gate.post_open = faultless && (carry || healthy);
}

fn finish_post(mut state: Option<ResMut<SimulationState>>, mut gate: ResMut<AuthorityGate>) {
    *gate = AuthorityGate::default();
    if let Some(state) = state.as_mut() {
        state.set_step_authorized(false);
    }
}

/// 逐集合安装门控，并给直接排在 `ActorSet::PreCollect` 之前的 `begin_tick`
/// 注入同一固定步条件。
///
/// 每个集合使用独立条件实例，避免 Bevy 的 set `run_if` 单次缓存把后续阶段
/// 一起放行（尤其步中发生的故障）；集合条件也覆盖安装后才加入的插件系统。
pub(crate) fn install_authority_gate<Pre, MP, Fixed, MF, Post, MS>(
    app: &mut App,
    pre: Pre,
    fixed: Fixed,
    post: Post,
) where
    Pre: SystemCondition<MP> + Clone,
    Fixed: SystemCondition<MF> + Clone,
    Post: SystemCondition<MS> + Clone,
{
    for set in [
        InputSet::Collect,
        InputSet::Availability,
        InputSet::Apply,
        InputSet::Events,
    ] {
        app.configure_sets(FixedPreUpdate, set.run_if(pre.clone()));
    }
    for set in [
        GameplaySet::Input,
        GameplaySet::Availability,
        GameplaySet::Decision,
        GameplaySet::Motion,
        GameplaySet::Combat,
        GameplaySet::Reaction,
        GameplaySet::Cleanup,
    ] {
        app.configure_sets(FixedUpdate, set.run_if(fixed.clone()));
    }
    for set in [
        ActorSet::PreCollect,
        ActorSet::Collect,
        ActorSet::UpdateCapabilities,
        ActorSet::Dispatch,
        ActorSet::ApplyEffects,
        ActorSet::PostEffects,
        ActorSet::Simulate,
        ActorSet::PostSimulate,
    ] {
        app.configure_sets(FixedUpdate, set.run_if(fixed.clone()));
    }
    for set in [
        GameTickSet::Residency,
        GameTickSet::Streaming,
        GameTickSet::WorldChunk,
        GameTickSet::Gameplay,
    ] {
        app.configure_sets(FixedUpdate, set.run_if(fixed.clone()));
    }
    app.configure_sets(
        FixedUpdate,
        crate::world::actor::ActorAdmissionSet.run_if(fixed.clone()),
    );
    for set in [VoxelSet::Apply, VoxelSet::Collision, VoxelSet::Mesh] {
        app.configure_sets(FixedUpdate, set.run_if(fixed.clone()));
    }
    for set in [
        game_engine::voxel::PhysicsSystems::First,
        game_engine::voxel::PhysicsSystems::Prepare,
        game_engine::voxel::PhysicsSystems::StepSimulation,
        game_engine::voxel::PhysicsSystems::Writeback,
        game_engine::voxel::PhysicsSystems::Last,
    ] {
        app.configure_sets(FixedPostUpdate, set.run_if(post.clone()));
    }

    // `ActorRuntimePlugin` 的 `begin_tick` 只排在 `ActorSet::PreCollect` 之前，
    // 不属于任何集合；只给集合加条件仍会让它推进/清空 `ActorEffects`。
    // 仅补齐直接排在 PreCollect 之前的系统。其它插件、保存和诊断系统
    // 不应因安装顺序不同而被附加条件。关闭 debug 时系统名称也不可用。
    let fixed_condition = fixed;
    app.edit_schedule(FixedUpdate, move |schedule| {
        let graph = schedule.graph_mut();
        let Some(pre_collect) = graph.system_sets.get_key(ActorSet::PreCollect.intern()) else {
            return;
        };
        let gate_systems: Vec<_> = graph
            .system_sets
            .get_key(AuthorityGateInternal.intern())
            .map(|gate_set| {
                graph
                    .hierarchy()
                    .neighbors(NodeId::Set(gate_set))
                    .filter_map(|node| match node {
                        NodeId::System(key) => Some(key),
                        NodeId::Set(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let targets: Vec<_> = graph
            .systems
            .iter()
            .map(|(key, _, _)| key)
            .filter(|key| {
                !gate_systems.contains(key)
                    && graph
                        .dependency()
                        .neighbors(NodeId::System(*key))
                        .any(|node| node == NodeId::Set(pre_collect))
            })
            .collect();
        for key in targets {
            if let Some(conditions) = graph.systems.get_conditions_mut(key) {
                let condition: BoxedCondition =
                    Box::new(IntoSystem::into_system(fixed_condition.clone()));
                conditions.push(ConditionWithAccess::new(condition));
            }
        }
    });
}

/// 安装新版宿主门控与权威阶段条件。
pub(crate) fn install(app: &mut App) {
    app.init_resource::<AuthorityGate>()
        .add_systems(
            FixedPreUpdate,
            begin_pre
                .in_set(AuthorityGateInternal)
                .before(InputSet::Collect),
        )
        .add_systems(
            FixedUpdate,
            begin_fixed
                .in_set(AuthorityGateInternal)
                .before(GameplaySet::Input)
                .before(ActorSet::PreCollect)
                .before(GameTickSet::Residency)
                .before(GameTickSet::Streaming)
                .before(GameTickSet::WorldChunk)
                .before(GameTickSet::Gameplay)
                .before(crate::world::actor::ActorAdmissionSet)
                .before(VoxelSet::Apply)
                .before(VoxelSet::Collision)
                .before(VoxelSet::Mesh),
        )
        .add_systems(
            FixedUpdate,
            finish_fixed
                .in_set(AuthorityGateInternal)
                .after(GameplaySet::Cleanup)
                .after(ActorSet::PostSimulate)
                .after(GameTickSet::Residency)
                .after(GameTickSet::Streaming)
                .after(GameTickSet::WorldChunk)
                .after(GameTickSet::Gameplay)
                .after(crate::world::actor::ActorAdmissionSet)
                .after(VoxelSet::Apply)
                .after(VoxelSet::Collision)
                .after(VoxelSet::Mesh),
        );

    let begin_post = begin_post
        .in_set(AuthorityGateInternal)
        .before(crate::input::adapter::update_actor_input_caps)
        .before(game_engine::rollback::RenderSampleSystems);
    let begin_post = begin_post
        .before(game_engine::voxel::PhysicsSystems::First)
        .before(crate::gameplay::physics_player::PhysicsPlayerOutput);
    app.add_systems(FixedPostUpdate, begin_post);

    let finish_post = finish_post
        .in_set(AuthorityGateInternal)
        .after(crate::input::adapter::update_actor_input_caps)
        .after(game_engine::rollback::RenderSampleSystems)
        .after(game_engine::voxel::PhysicsSystems::Last)
        .after(crate::gameplay::physics_player::PhysicsPlayerOutput);
    app.add_systems(FixedPostUpdate, finish_post);

    install_authority_gate(app, pre_healthy, fixed_healthy, post_healthy);
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;

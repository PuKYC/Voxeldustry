//! RuleFault 后的权威固定步门控。
//!
//! 故障不能只暂停规则系统：输入在 `FixedPreUpdate`，玩法/Actor/移动在
//! `FixedUpdate`，物理与角色收尾在 `FixedPostUpdate`，Avian 又在其内部运行
//! `PhysicsSchedule`。这里把各阶段已有的公开集合统一挂到同一条件上，
//! 同时保留流式、存档拒写守卫、网络保护与诊断分发。
//!
//! 旧宿主用 `RuleFault` 判断；新版宿主复用同一安装器，但传入按暂停/故障
//! 状态区分的条件工厂。

use super::RuleFault;
use crate::gameplay::GameplaySet;
use bevy::ecs::schedule::{
    BoxedCondition, ConditionWithAccess, NodeId, SystemCondition, SystemSet,
};
use bevy::ecs::system::IntoSystem;
use bevy::prelude::*;
use game_engine::actor::ActorSet;
use game_engine::input::InputSet;
use game_engine::residency::GameTickSet;
use game_engine::voxel::VoxelSet;

/// 仅当没有规则故障时允许权威模拟继续。
///
/// 未安装规则运行时的世界（world-only、只读或旧测试）没有 `RuleFault`，
/// 条件保持为真，不改变无故障与读档路径的行为。
pub fn simulation_healthy(fault: Option<Res<RuleFault>>) -> bool {
    fault.is_none_or(|fault| fault.0.is_none())
}

pub(crate) fn install(app: &mut App) {
    install_authority_gate(
        app,
        simulation_healthy,
        simulation_healthy,
        simulation_healthy,
    );
}

/// 逐集合安装门控，并给直接排在 `ActorSet::PreCollect` 之前的 `begin_tick`
/// 注入同一固定步条件。
///
/// 每个集合使用独立条件实例，避免 Bevy 的 set `run_if` 单次缓存把后续阶段
/// 一起放行（尤其步中发生的故障）；集合条件也覆盖安装后才加入的插件系统。
/// 门控器自身的开始/结束系统标记；图扫描必须排除这些系统，避免把
/// `begin_fixed`（同样排在 `ActorSet::PreCollect` 之前）误挂上条件。
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AuthorityGateInternal;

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
    #[cfg(feature = "physics")]
    for set in [
        game_engine::voxel::PhysicsSystems::First,
        game_engine::voxel::PhysicsSystems::Prepare,
        game_engine::voxel::PhysicsSystems::StepSimulation,
        game_engine::voxel::PhysicsSystems::Writeback,
        game_engine::voxel::PhysicsSystems::Last,
    ] {
        app.configure_sets(FixedPostUpdate, set.run_if(post.clone()));
    }
    #[cfg(not(feature = "physics"))]
    let _ = post;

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

#[cfg(test)]
#[path = "fault_tests.rs"]
mod tests;

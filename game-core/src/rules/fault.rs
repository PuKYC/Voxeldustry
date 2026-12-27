//! RuleFault 后的权威固定步门控。
//!
//! 故障不能只暂停规则系统：输入在 `FixedPreUpdate`，玩法/Actor/移动在
//! `FixedUpdate`，物理与角色收尾在 `FixedPostUpdate`，Avian 又在其内部运行
//! `PhysicsSchedule`。这里把各阶段已有的公开集合统一挂到同一条件上，
//! 同时保留流式、存档拒写守卫、网络保护与诊断分发。

use super::RuleFault;
use crate::gameplay::GameplaySet;
use bevy::ecs::schedule::{BoxedCondition, ConditionWithAccess, NodeId, SystemSet};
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

fn fault_condition() -> BoxedCondition {
    Box::new(IntoSystem::into_system(simulation_healthy))
}

pub(crate) fn install(app: &mut App) {
    app.configure_sets(
        FixedPreUpdate,
        (
            InputSet::Collect,
            InputSet::Availability,
            InputSet::Apply,
            InputSet::Events,
        )
            .run_if(simulation_healthy),
    );
    app.configure_sets(
        FixedUpdate,
        (
            GameplaySet::Input,
            GameplaySet::Availability,
            GameplaySet::Decision,
            GameplaySet::Motion,
            GameplaySet::Combat,
            GameplaySet::Reaction,
            GameplaySet::Cleanup,
        )
            .run_if(simulation_healthy),
    );
    app.configure_sets(
        FixedUpdate,
        (
            ActorSet::PreCollect,
            ActorSet::Collect,
            ActorSet::UpdateCapabilities,
            ActorSet::Dispatch,
            ActorSet::ApplyEffects,
            ActorSet::PostEffects,
            ActorSet::Simulate,
            ActorSet::PostSimulate,
        )
            .run_if(simulation_healthy),
    );
    app.configure_sets(
        FixedUpdate,
        (
            GameTickSet::Gameplay,
            crate::world::actor::ActorAdmissionSet,
            VoxelSet::Apply,
            VoxelSet::Collision,
            VoxelSet::Mesh,
        )
            .run_if(simulation_healthy),
    );
    #[cfg(feature = "physics")]
    app.configure_sets(
        FixedPostUpdate,
        (
            game_engine::voxel::PhysicsSystems::First,
            game_engine::voxel::PhysicsSystems::Prepare,
            game_engine::voxel::PhysicsSystems::StepSimulation,
            game_engine::voxel::PhysicsSystems::Writeback,
            game_engine::voxel::PhysicsSystems::Last,
        )
            .run_if(simulation_healthy),
    );

    // `ActorRuntimePlugin` 的 `begin_tick` 只排在 `ActorSet::PreCollect` 之前，
    // 不属于任何集合；只给集合加条件仍会让它推进/清空 `ActorEffects`。
    // 仅补齐直接排在 PreCollect 之前的系统。其它插件、保存和诊断系统
    // 不应因安装顺序不同而被附加条件。关闭 debug 时系统名称也不可用。
    app.edit_schedule(FixedUpdate, |schedule| {
        let graph = schedule.graph_mut();
        let Some(pre_collect) = graph.system_sets.get_key(ActorSet::PreCollect.intern()) else {
            return;
        };
        let targets: Vec<_> = graph
            .systems
            .iter()
            .map(|(key, _, _)| key)
            .filter(|key| {
                graph
                    .dependency()
                    .neighbors(NodeId::System(*key))
                    .any(|node| node == NodeId::Set(pre_collect))
            })
            .collect();
        for key in targets {
            if let Some(conditions) = graph.systems.get_conditions_mut(key) {
                conditions.push(ConditionWithAccess::new(fault_condition()));
            }
        }
    });
}

#[cfg(test)]
#[path = "fault_tests.rs"]
mod tests;

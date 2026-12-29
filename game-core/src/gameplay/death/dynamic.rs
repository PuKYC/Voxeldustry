//! 动态生存宿主的伤害消费接线。
//!
//! 动态模式下生命/饥饿真值只存在 `DynamicWorld` 中。本模块复用现有 `DamageEvent`
//! 消息与原子 `settle_damage_batch`，不写原生 `ExactHealth` / `Hunger`。

use bevy::ecs::message::MessageCursor;
use bevy::prelude::*;
use game_engine::identity::StableEntityId;
use game_engine::simulation::SimulationState;

use crate::simulation_rules::storage::DynamicSurvivalStorage;

use super::{DamageEvent, PendingDespawn};

/// 消费 `DamageEvent` 并按稳定 ID 原子结算到动态生命。
///
/// - 空批在读取消息后立即返回，不查询实体也不调用会全 World 扫描的结算接口；
/// - 目标带 `PendingDespawn` 或缺少稳定 ID 时忽略，不产生替代主体；
/// - 结算失败时向运行时报告宿主故障，阻止后续 Reaction、恢复与存盘，
///   且失败批次不产生部分写入。
pub(super) fn damage_system(world: &mut World, mut cursor: Local<MessageCursor<DamageEvent>>) {
    let events: Vec<(Entity, i32)> = {
        let Some(messages) = world.get_resource::<Messages<DamageEvent>>() else {
            return;
        };
        cursor
            .read(messages)
            .map(|event| (event.entity, event.amount))
            .collect()
    };
    if events.is_empty() {
        return;
    }

    let mut requests = Vec::with_capacity(events.len());
    for (entity, amount) in events {
        let Ok(entity_ref) = world.get_entity(entity) else {
            continue;
        };
        if entity_ref.contains::<PendingDespawn>() {
            continue;
        }
        let Some(stable_id) = entity_ref.get::<StableEntityId>() else {
            continue;
        };
        requests.push((stable_id.0, amount));
    }
    if requests.is_empty() {
        return;
    }

    let Some(storage) = world.get_resource::<DynamicSurvivalStorage>().cloned() else {
        fail_host(
            world,
            "dynamic survival damage rejected: DynamicSurvivalStorage resource is missing"
                .to_string(),
        );
        return;
    };
    if let Err(error) = storage.settle_damage_batch(world, &requests) {
        fail_host(
            world,
            format!("dynamic survival damage settlement failed: {error}"),
        );
    }
}

fn fail_host(world: &mut World, message: String) {
    error!("{message}");
    if let Some(mut state) = world.get_resource_mut::<SimulationState>() {
        state.fail_host(message);
    }
}

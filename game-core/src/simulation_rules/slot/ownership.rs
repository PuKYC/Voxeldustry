//! 新版生存槽的可选分区配置与动态归属读取。
//!
//! 只有显式插入并注册分区的 [`SurvivalPartitionConfig`] 才允许实体写入归属
//! 模块；未插入配置时所有实体保持常驻。ECS 组件 [`SurvivalSaveOwnership`]
//! 标记稳定实体的分区覆盖，未标记的稳定实体默认常驻。宿主参与者（参与者、
//! Actor 或待死亡状态）不允许标记为临时丢弃。

use std::collections::BTreeMap;

use bevy::prelude::{Component, Entity, Resource, Transform, World};
use game_engine::actor::ActorInstance;
use game_engine::identity::StableEntityId;
use game_engine::input::control::{ControlledBy, LocalPlayer};
use game_engine::input::snapshot::PlayerInput;
use game_engine::snapshot::{
    GlobalSnapshot, OwnershipError, OwnershipMap, OwnershipRegistry, SaveOwnership,
};
use game_engine::voxel::VoxVolume;

use crate::gameplay::death::PendingDespawn;
use crate::gameplay::{Facing, Velocity};
use crate::privacy::CoreRequiredPerception;
use crate::static_data::prototype::Prototype;

/// 显式可选的分区配置资源。
///
/// 未插入该资源时等价于空配置（没有已注册分区，全部实体常驻，且不允许临时
/// 实体）；需要分区时在活 World 与打开候选 `App` 中插入同一份注册配置。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct SurvivalPartitionConfig {
    registry: OwnershipRegistry,
}

impl SurvivalPartitionConfig {
    /// 空配置：不注册任何分区，关闭临时实体。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 显式设置总量、常驻与临时实体预算。
    #[must_use]
    pub fn with_budgets(
        mut self,
        max_total_entities: usize,
        max_global_entities: usize,
        max_transient_entities: usize,
    ) -> Self {
        let registry = std::mem::take(&mut self.registry).with_budgets(
            max_total_entities,
            max_global_entities,
            max_transient_entities,
        );
        self.registry = registry;
        self
    }

    /// 显式注册一个 `(provider, key)` 分区及其实体数量上限。
    pub fn register_partition(
        &mut self,
        provider: &str,
        key: &str,
        max_entities: usize,
    ) -> Result<(), OwnershipError> {
        self.registry
            .register_partition(provider, key, max_entities)
    }

    /// 链式注册一个分区。
    pub fn with_partition(
        mut self,
        provider: &str,
        key: &str,
        max_entities: usize,
    ) -> Result<Self, OwnershipError> {
        self.register_partition(provider, key, max_entities)?;
        Ok(self)
    }

    /// 底层归属注册表。
    #[must_use]
    pub fn registry(&self) -> &OwnershipRegistry {
        &self.registry
    }
}

/// 标记稳定实体保存归属的 ECS 组件。
///
/// 没有该组件的稳定实体按常驻（global）保存；`Partition` 覆盖为显式注册的
/// 分区块；`Transient` 仅允许可丢弃且不影响未来模拟的实体。
#[derive(Component, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SurvivalSaveOwnership {
    Partition { provider: String, key: String },
    Transient,
}

impl SurvivalSaveOwnership {
    /// 标记实体归属到指定分区。
    #[must_use]
    pub fn partition(provider: impl Into<String>, key: impl Into<String>) -> Self {
        Self::Partition {
            provider: provider.into(),
            key: key.into(),
        }
    }

    /// 标记实体为可丢弃临时实体。
    #[must_use]
    pub fn transient() -> Self {
        Self::Transient
    }
}

impl From<&SurvivalSaveOwnership> for SaveOwnership {
    fn from(ownership: &SurvivalSaveOwnership) -> Self {
        match ownership {
            SurvivalSaveOwnership::Partition { provider, key } => Self::Partition {
                provider: provider.clone(),
                key: key.clone(),
            },
            SurvivalSaveOwnership::Transient => Self::Transient,
        }
    }
}

/// 读取世界中的可选分区配置；缺失时使用未注册任何分区的默认配置。
pub(super) fn registry_from_world(world: &World) -> OwnershipRegistry {
    world
        .get_resource::<SurvivalPartitionConfig>()
        .map(|config| config.registry.clone())
        .unwrap_or_default()
}

fn is_host_participant(world: &World, entity: Entity) -> bool {
    world.get::<Transform>(entity).is_some()
        || world.get::<Velocity>(entity).is_some()
        || world.get::<Facing>(entity).is_some()
        || world.get::<LocalPlayer>(entity).is_some()
        || world.get::<ControlledBy>(entity).is_some()
        || world.get::<PlayerInput>(entity).is_some()
        || world.get::<Prototype>(entity).is_some()
        || world.get::<CoreRequiredPerception>(entity).is_some()
        || world.get::<ActorInstance>(entity).is_some()
        || world.get::<PendingDespawn>(entity).is_some()
        || world.get::<VoxVolume>(entity).is_some()
}

/// 在保存时动态读取所有已保存稳定实体当前的 ECS 归属标记。
///
/// 只覆盖检查点快照中实际保存的主体，因此纯表现渲染组等未进入快照的实体不会
/// 被写入归属表；未标记实体归为常驻；宿主参与者不得标记为 `Transient`。分区
/// 标签与预算在后续归属分解校验中统一拒绝，不在读取阶段缓存归属。
pub(super) fn ownership_from_world(
    world: &mut World,
    snapshot: &GlobalSnapshot,
) -> Result<OwnershipMap, OwnershipError> {
    let live: BTreeMap<u64, (Entity, Option<SurvivalSaveOwnership>)> = {
        let mut query = world.query::<(Entity, &StableEntityId, Option<&SurvivalSaveOwnership>)>();
        query
            .iter(world)
            .map(|(entity, stable, marker)| (stable.0, (entity, marker.cloned())))
            .collect()
    };
    let mut ownership = OwnershipMap::new();
    for item in &snapshot.entities {
        let (entity, marker) = live
            .get(&item.id.0)
            .ok_or(OwnershipError::MissingOwnership(item.id))?;
        let owner = match marker {
            None => SaveOwnership::Global,
            Some(marker) => {
                let owner = SaveOwnership::from(marker);
                if matches!(owner, SaveOwnership::Transient) && is_host_participant(world, *entity)
                {
                    return Err(OwnershipError::TransientAffectsSimulation(item.id));
                }
                owner
            }
        };
        ownership.insert(item.id, owner);
    }
    Ok(ownership)
}

/// 恢复后按重组归属给实体重新挂上分区标记组件。
pub(super) fn restore_components(
    world: &mut World,
    ownership: &OwnershipMap,
) -> Result<(), OwnershipError> {
    let entities: BTreeMap<u64, Entity> = {
        let mut query = world.query::<(Entity, &StableEntityId)>();
        query
            .iter(world)
            .map(|(entity, stable)| (stable.0, entity))
            .collect()
    };
    for (stable, owner) in ownership.iter() {
        match owner {
            SaveOwnership::Global => {}
            SaveOwnership::Partition { provider, key } => {
                let entity = entities
                    .get(&stable.0)
                    .copied()
                    .ok_or(OwnershipError::UnknownEntity(stable))?;
                world
                    .entity_mut(entity)
                    .insert(SurvivalSaveOwnership::partition(
                        provider.clone(),
                        key.clone(),
                    ));
            }
            SaveOwnership::Transient => {
                return Err(OwnershipError::TransientAffectsSimulation(stable));
            }
        }
    }
    Ok(())
}

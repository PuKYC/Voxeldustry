//! 固定步结束后的内存检查点。恢复目标是独立、尚未推进的候选 World。
mod archive;
mod participant;
#[cfg(test)]
mod tests;
use super::{
    runtime::{Active, State},
    Hunger, PreparedRules, RuleFault, RuleTick,
};
use crate::{actor::ActorCheckpoint, gameplay::death::DeathCheckpoint, privacy::ExactHealth};
use archive::SimulationIdentity;
use bevy::prelude::*;
use game_engine::identity::{StableEntityId, StableEntityIndex, StableIdAllocator};
use participant::Participant;
use std::collections::{BTreeMap, BTreeSet};

struct Shell {
    id: StableEntityId,
    health: Option<ExactHealth>,
    hunger: Option<Hunger>,
    participant: Option<Participant>,
    entries: BTreeMap<usize, Active>,
}

/// 已从 `core:config` / `core:identity` 解码的只读规则配置摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedRuleConfig {
    pub identity: [u8; 32],
    pub rules: [u8; 32],
    pub step: std::time::Duration,
    pub survival: bool,
    /// 旧 v3 存档没有 `core:identity` 时为 None。
    pub modules: Option<crate::rules::DefinitionIdentity>,
}

/// 只读检查点的计时与发号边界；不安装运行时资源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RuleClock {
    pub tick: u64,
    pub next_id: Option<u64>,
}

/// 只读预检产物：全部结构/引用校验在改世界前完成，随后仅恢复展示组件。
pub(crate) struct PreparedRuleReadOnly {
    clock: RuleClock,
    shells: Vec<Shell>,
    actors: ActorCheckpoint,
    deaths: DeathCheckpoint,
}

impl PreparedRuleReadOnly {
    /// 在阶段一之后恢复主体壳与展示组件；不安装规则、Actor 或死亡运行时。
    pub(crate) fn restore_display(self, world: &mut World) -> Result<RuleClock, String> {
        let mut existing = BTreeMap::new();
        for (entity, id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
            if existing.insert(id.0, entity).is_some() {
                return Err("unexpected or duplicate stable subject".into());
            }
        }
        let missing = self
            .shells
            .iter()
            .filter(|s| !existing.contains_key(&s.id.0))
            .count();
        let mut entities: Vec<_> = (0..missing).map(|_| world.spawn_empty().id()).collect();
        entities.sort_unstable();
        let mut free = entities.into_iter();
        for shell in self.shells {
            let entity = existing
                .get(&shell.id.0)
                .copied()
                .or_else(|| free.next())
                .ok_or("missing entity shell")?;
            if let Some(mut index) = world.get_resource_mut::<StableEntityIndex>() {
                index.insert(shell.id, entity);
            }
            let mut target = world.entity_mut(entity);
            target.insert(shell.id);
            if let Some(participant) = shell.participant {
                participant.install(&mut target, true)?;
            }
            if let Some(hp) = shell.health {
                target.insert(hp);
            }
            if let Some(hunger) = shell.hunger {
                target.insert(hunger);
            }
        }
        self.actors.validate_read_only(world)?;
        self.deaths.validate_read_only(world)?;
        Ok(self.clock)
    }
}

/// 只负责规则、角色、生产者及其稳定实体壳；地形和其他游戏组件由宿主恢复。
pub struct RuleCheckpoint {
    simulation: SimulationIdentity,
    tick: RuleTick,
    next_id: Option<u64>,
    shells: Vec<Shell>,
    actors: ActorCheckpoint,
    deaths: DeathCheckpoint,
}

fn definition(world: &World) -> Result<[u8; 32], String> {
    if let Some(reason) = world.get_resource::<RuleFault>().and_then(|f| f.0.as_ref()) {
        return Err(format!("faulted rules: {reason}"));
    }
    world
        .get_resource::<PreparedRules>()
        .map(PreparedRules::fingerprint)
        .ok_or_else(|| "missing rules".into())
}

fn shells(world: &mut World) -> Result<Vec<Shell>, String> {
    let mut ids = BTreeSet::new();
    let mut records = BTreeMap::new();
    let mut query = world.query::<(
        Entity,
        Option<&StableEntityId>,
        Option<&ExactHealth>,
        Option<&Hunger>,
    )>();
    let state = world.get_resource::<State>().ok_or("rules not installed")?;
    for (entity, id, health, hunger) in query.iter(world) {
        let entries = state.active.get(&entity);
        let Some(&id) = id else {
            if health.is_some() || hunger.is_some() || entries.is_some() {
                return Err(format!("missing StableEntityId for {entity:?}"));
            }
            continue;
        };
        if !ids.insert(id.0) {
            return Err(format!("duplicate StableEntityId {}", id.0));
        }
        records.insert(
            entity,
            Shell {
                id,
                health: health.copied(),
                hunger: hunger.copied(),
                participant: Participant::capture(world, entity),
                entries: entries.cloned().unwrap_or_default(),
            },
        );
    }
    if state.active.keys().any(|e| !records.contains_key(e)) {
        return Err("unobserved rule subject removal".into());
    }
    Ok(records.into_values().collect())
}

impl RuleCheckpoint {
    /// 在 Cleanup 完成后调用；发现未登记的规则主体时拒绝生成快照。
    pub fn capture(world: &mut World) -> Result<Self, String> {
        let simulation = SimulationIdentity::capture(world)?;
        let tick = *world
            .get_resource::<RuleTick>()
            .ok_or("rules not installed")?;
        let shells = shells(world)?;
        let next_id = world
            .get_resource::<StableIdAllocator>()
            .map(StableIdAllocator::next_id);
        if next_id.is_some_and(|next| shells.iter().any(|s| s.id.0 >= next)) {
            return Err("stable id allocator behind subjects".into());
        }
        Ok(Self {
            simulation,
            tick,
            shells,
            next_id,
            actors: ActorCheckpoint::capture(world)?,
            deaths: DeathCheckpoint::capture(world)?,
        })
    }

    /// 在已安装相同插件和定义的空候选世界建壳；任何失败均应丢弃候选世界。
    pub fn restore(self, world: &mut World) -> Result<(), String> {
        self.install(world, false)
    }

    fn install(self, world: &mut World, disk: bool) -> Result<(), String> {
        self.simulation.validate(world)?;
        if world.get_resource::<RuleTick>() != Some(&RuleTick(0)) {
            return Err("restore requires a fresh world".into());
        }
        let mut existing = BTreeMap::new();
        for (entity, id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
            if !disk || existing.insert(id.0, entity).is_some() {
                return Err("unexpected or duplicate stable subject".into());
            }
        }
        if let Some(next) = self.next_id {
            world
                .get_resource_mut::<StableIdAllocator>()
                .ok_or("missing stable id allocator")?
                .restore(next);
        }
        let mut state = State::default();
        let missing = self
            .shells
            .iter()
            .filter(|s| !existing.contains_key(&s.id.0))
            .count();
        let mut entities: Vec<_> = (0..missing).map(|_| world.spawn_empty().id()).collect();
        entities.sort_unstable();
        let mut free = entities.into_iter();
        for shell in self.shells {
            let entity = existing
                .get(&shell.id.0)
                .copied()
                .or_else(|| free.next())
                .ok_or("missing entity shell")?;
            if let Some(mut index) =
                world.get_resource_mut::<game_engine::identity::StableEntityIndex>()
            {
                index.insert(shell.id, entity);
            }
            let mut target = world.entity_mut(entity);
            target.insert(shell.id);
            if let Some(participant) = shell.participant {
                participant.install(&mut target, disk)?;
            }
            if let Some(hp) = shell.health {
                target.insert(hp);
            }
            if let Some(hunger) = shell.hunger {
                target.insert(hunger);
            }
            for (index, active) in shell.entries {
                state.set(entity, index, Some(active));
            }
        }
        self.actors.restore(world)?;
        world.insert_resource(self.tick);
        self.deaths.restore(world)?;
        world.insert_resource(state);
        Ok(())
    }
}

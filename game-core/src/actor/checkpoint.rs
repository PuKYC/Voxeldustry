//! 固定帧边界的内存检查点与独立的 V1 编码。

mod v1;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use bevy::prelude::*;
use game_engine::actor::{
    ActorEffect, ActorInstance, ActorProducerParts, ActorRuntime, ExtensionIdAllocator, InboxParts,
    WorldParts,
};
use game_engine::identity::StableEntityId;

use crate::input::ActorInputProducers;

/// Actor 运行时及输入生产者；实体引用已替换为稳定 ID。
#[derive(Clone, Debug, PartialEq)]
pub struct ActorCheckpoint {
    parts: Option<WorldParts<StableEntityId>>,
    inputs: BTreeMap<u64, ActorProducerParts>,
}

fn shells(world: &mut World) -> Result<HashMap<StableEntityId, Entity>, String> {
    let mut shells = HashMap::new();
    for (entity, &id) in world.query::<(Entity, &StableEntityId)>().iter(world) {
        if shells.insert(id, entity).is_some() {
            return Err(format!("duplicate StableEntityId {}", id.0));
        }
    }
    Ok(shells)
}

impl ActorCheckpoint {
    /// 在固定帧之间捕获，拒绝尚未收集的消息和不完整的实体映射。
    pub fn capture(world: &mut World) -> Result<Self, String> {
        let inputs = world
            .get_resource::<ActorInputProducers>()
            .map(ActorInputProducers::to_parts)
            .unwrap_or_default();
        if !world.contains_resource::<ActorRuntime>() {
            if !inputs.is_empty() || world.query::<&ActorInstance>().iter(world).next().is_some() {
                return Err("Actor state without ActorRuntime".into());
            }
            return Ok(Self {
                parts: None,
                inputs,
            });
        }

        let parts = WorldParts::capture(world).map_err(|e| e.to_string())?;
        ActorInputProducers::from_parts(&inputs, parts.runtime.allocator.next_producer)?;
        // 不能依赖尚未同步的 StableEntityIndex；检查源世界中 ID 的唯一性。
        shells(world)?;
        let parts = parts.try_map_entities(|entity| {
            world
                .get::<StableEntityId>(entity)
                .copied()
                .ok_or_else(|| format!("missing StableEntityId for {entity:?}"))
        })?;
        Ok(Self {
            parts: Some(parts),
            inputs,
        })
    }

    /// 只读访问：Actor 运行时存在时返回逻辑 tick。
    pub(crate) fn tick(&self) -> Option<u64> {
        self.parts.as_ref().map(|parts| parts.runtime.tick)
    }

    /// 只读访问：按捕获时源 Entity 顺序返回 Actor 主体稳定 ID。
    pub(crate) fn ordered_entities(&self) -> Result<Vec<StableEntityId>, String> {
        let Some(parts) = &self.parts else {
            if !self.inputs.is_empty() {
                return Err("Actor inputs without runtime".into());
            }
            return Ok(Vec::new());
        };
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::with_capacity(parts.entities.len());
        for item in &parts.entities {
            if !seen.insert(item.entity.0) {
                return Err(format!("duplicate Actor entity {}", item.entity.0));
            }
            ordered.push(item.entity);
        }
        Ok(ordered)
    }

    /// 只读预检：引用、计时器、初始效果与收件箱必须指向冻结主体集合。
    pub(crate) fn validate_subjects(&self, subjects: &BTreeSet<u64>) -> Result<(), String> {
        let Some(parts) = &self.parts else {
            if !self.inputs.is_empty() {
                return Err("Actor inputs without runtime".into());
            }
            return Ok(());
        };
        ExtensionIdAllocator::from_parts(parts.runtime.allocator)
            .map_err(|error| error.to_string())?;
        ActorInputProducers::from_parts(&self.inputs, parts.runtime.allocator.next_producer)?;
        if parts.runtime.fixed_timestep.is_zero() {
            return Err("invalid Actor fixed timestep".into());
        }
        if parts.runtime.tick >= u64::MAX - 1 {
            return Err("Actor tick exhausted".into());
        }
        let check = |id: StableEntityId| {
            if subjects.contains(&id.0) {
                Ok(())
            } else {
                Err(format!("missing Actor entity reference {}", id.0))
            }
        };
        for item in &parts.entities {
            check(item.entity)?;
        }
        for timer in &parts.runtime.timers.entries {
            check(timer.target)?;
        }
        for (target, _) in &parts.runtime.initial {
            check(*target)?;
        }
        for message in &parts.runtime.inbox {
            match message {
                InboxParts::Actor(target, _, _) | InboxParts::Capability(target, _, _) => {
                    check(*target)?
                }
            }
        }
        let mut owners = HashMap::new();
        let mut expected: HashMap<(StableEntityId, game_engine::actor::TimerKey), u64> =
            HashMap::new();
        let step = parts.runtime.fixed_timestep;
        for item in &parts.entities {
            let Some(actor) = &item.actor else {
                continue;
            };
            if owners.insert(item.entity, actor).is_some() {
                return Err(format!("duplicate Actor entity {}", item.entity.0));
            }
            if actor.spawn_tick > parts.runtime.tick {
                return Err("invalid Actor spawn tick".into());
            }
            for timer in &actor.machine.timers {
                let ticks = timer.delay.as_nanos().div_ceil(step.as_nanos()).max(1);
                let total = u64::try_from(ticks).map_err(|_| "invalid Actor timer".to_string())?;
                if total == 0
                    || expected
                        .insert((item.entity, timer.key.clone()), total)
                        .is_some()
                {
                    return Err("invalid Actor timer".into());
                }
            }
        }
        for timer in &parts.runtime.timers.entries {
            let total = expected
                .remove(&(timer.target, timer.key.clone()))
                .ok_or("invalid Actor timer state")?;
            if timer.remaining_ticks == 0
                || timer.remaining_ticks > total
                || parts
                    .runtime
                    .tick
                    .checked_add(timer.remaining_ticks)
                    .is_none()
            {
                return Err("invalid Actor timer state".into());
            }
        }
        if !expected.is_empty() {
            return Err("invalid Actor timer state".into());
        }
        for (target, effect) in &parts.runtime.initial {
            let actor = owners.get(target).ok_or("invalid Actor initial target")?;
            if actor.spawn_tick != parts.runtime.tick {
                return Err("invalid Actor initial target".into());
            }
            match effect {
                ActorEffect::ActionStarted(intent)
                | ActorEffect::ActionPhaseChanged(intent)
                | ActorEffect::ActionExecuted(intent)
                | ActorEffect::ActionStopped(intent)
                    if intent.instance.raw() == 0
                        || intent.instance.raw() > actor.machine.context.last_action =>
                {
                    return Err("invalid Actor initial effect".into());
                }
                ActorEffect::Movement(movement)
                    if *movement != actor.machine.context.intents.movement =>
                {
                    return Err("invalid Actor initial effect".into());
                }
                _ => {}
            }
        }
        for message in &parts.runtime.inbox {
            let target = match message {
                InboxParts::Actor(target, _, _) | InboxParts::Capability(target, _, _) => target,
            };
            if !owners.contains_key(target) {
                return Err("Actor inbox target is not an actor".into());
            }
        }
        Ok(())
    }

    /// 只读静态校验：结构、计时器、引用和实体次序；不安装 Actor 运行时或资源。
    pub(crate) fn validate_read_only(&self, world: &World) -> Result<(), String> {
        let has_instance = world
            .iter_entities()
            .any(|entity| entity.get::<ActorInstance>().is_some());
        let Some(parts) = &self.parts else {
            if !self.inputs.is_empty() {
                return Err("Actor inputs without runtime".into());
            }
            if has_instance {
                return Err("unexpected ActorInstance in destination".into());
            }
            return Ok(());
        };
        if has_instance {
            return Err("unexpected ActorInstance in destination".into());
        }
        let mut shells = HashMap::new();
        let mut subject_ids = BTreeSet::new();
        for entity in world.iter_entities() {
            if let Some(id) = entity.get::<StableEntityId>() {
                if shells.insert(*id, entity.id()).is_some() {
                    return Err(format!("duplicate StableEntityId {}", id.0));
                }
                subject_ids.insert(id.0);
            }
        }
        self.validate_subjects(&subject_ids)?;
        let mapped: Vec<Entity> = parts
            .entities
            .iter()
            .map(|item| {
                shells
                    .get(&item.entity)
                    .copied()
                    .ok_or_else(|| format!("missing destination StableEntityId {}", item.entity.0))
            })
            .collect::<Result<_, _>>()?;
        // 上游 capture 按 Entity 升序导出。重排可能改变跨角色发布次序。
        if !mapped.is_sorted_by_key(|entity| *entity) {
            return Err("destination Actor entity order differs from checkpoint".into());
        }
        Ok(())
    }

    /// 目标须已安装同一运行时并按源 Entity 相对次序建壳，不能预先 attach。
    pub fn restore(self, world: &mut World) -> Result<(), String> {
        let Some(parts) = self.parts else {
            if world.query::<&ActorInstance>().iter(world).next().is_some() {
                return Err("unexpected ActorInstance in destination".into());
            }
            return Ok(());
        };
        let inputs =
            ActorInputProducers::from_parts(&self.inputs, parts.runtime.allocator.next_producer)?;
        let shells = shells(world)?;
        let parts = parts.try_map_entities(|id| {
            shells
                .get(&id)
                .copied()
                .ok_or_else(|| format!("missing destination StableEntityId {}", id.0))
        })?;
        // 上游 capture 按 Entity 升序导出。重排可能改变跨角色发布次序。
        if !parts.entities.is_sorted_by_key(|item| item.entity) {
            return Err("destination Actor entity order differs from checkpoint".into());
        }
        parts.prepare(world).map_err(|e| e.to_string())?.apply();
        world.insert_resource(inputs);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::{archetype_for_player, attach_actor, CoreActorPlugin};
    use crate::input::{
        control::ControlledBy, control::InputSourceId, jump_mask, snapshot::PlayerInput,
    };
    use game_engine::actor::{ActorEvent, ActorMessage, ActorProducer};

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(CoreActorPlugin);
        app
    }

    fn shell(world: &mut World, id: u64) -> Entity {
        world
            .spawn((
                StableEntityId(id),
                ControlledBy {
                    source: InputSourceId(5),
                },
                PlayerInput {
                    pressed: jump_mask(),
                    ..PlayerInput::NONE
                },
            ))
            .id()
    }

    #[test]
    fn independent_world_resumes_producer_and_runtime() {
        let mut live = app();
        let live = live.world_mut();
        let actor = shell(live, 17);
        let player = archetype_for_player(live.resource::<ActorRuntime>());
        attach_actor(live, actor, player).unwrap();
        live.write_message(ActorMessage {
            target: actor,
            order: ActorProducer::new(99).next_order(),
            event: ActorEvent::Move,
        });
        assert!(ActorCheckpoint::capture(live).is_err());
        live.run_schedule(FixedUpdate);
        let saved = ActorCheckpoint::capture(live).unwrap();
        let bytes = saved.encode_v1().unwrap();
        let decoded = ActorCheckpoint::decode_v1(&bytes).unwrap();
        assert_eq!(decoded, saved);
        assert_eq!(decoded.encode_v1().unwrap(), bytes);
        let first = saved.inputs[&5];

        let mut replay = app();
        let replay = replay.world_mut();
        replay.spawn_empty();
        let mapped = shell(replay, 17);
        assert_ne!(actor, mapped);
        decoded.restore(replay).unwrap();
        assert_eq!(ActorCheckpoint::capture(replay).unwrap(), saved);
        assert!(saved.restore(replay).is_err());

        live.run_schedule(FixedUpdate);
        replay.run_schedule(FixedUpdate);
        let resumed = ActorCheckpoint::capture(replay).unwrap();
        assert_eq!(resumed, ActorCheckpoint::capture(live).unwrap());
        assert_eq!(resumed.inputs[&5].id, first.id);
        // 上一步的显式 Move 使角色处于 Run；无轴输入先发 Stop，再发 jump。
        assert_eq!(resumed.inputs[&5].sequence, first.sequence + 2);
    }

    #[test]
    fn invalid_mapping_fails_before_installation() {
        let mut live = app();
        let live = live.world_mut();
        let player = archetype_for_player(live.resource::<ActorRuntime>());
        let a = live.spawn_empty().id();
        let b = live.spawn_empty().id();
        attach_actor(live, a, player).unwrap();
        attach_actor(live, b, player).unwrap();
        assert!(ActorCheckpoint::capture(live).is_err());
        live.entity_mut(a).insert(StableEntityId(1));
        live.entity_mut(b).insert(StableEntityId(1));
        assert!(ActorCheckpoint::capture(live).is_err());
        live.entity_mut(b).insert(StableEntityId(2));
        let saved = ActorCheckpoint::capture(live).unwrap();
        let mut replay = app();
        let replay = replay.world_mut();
        let first = shell(replay, 2);
        assert!(saved.clone().restore(replay).is_err());
        let second = shell(replay, 2);
        assert!(saved.clone().restore(replay).is_err());
        replay.entity_mut(second).insert(StableEntityId(1));
        assert!(saved.restore(replay).is_err());
        assert!(replay.get::<ActorInstance>(first).is_none());
        assert!(replay.get::<ActorInstance>(second).is_none());
    }

    #[test]
    fn absent_runtime_allows_plain_entities_only() {
        let mut world = World::new();
        world.spawn(StableEntityId(7));
        let empty = ActorCheckpoint::capture(&mut world).unwrap();
        assert!(empty.parts.is_none());
        let bytes = empty.encode_v1().unwrap();
        assert_eq!(ActorCheckpoint::decode_v1(&bytes).unwrap(), empty);
        empty.restore(&mut World::new()).unwrap();

        let mut live = app();
        let world = live.world_mut();
        let actor = shell(world, 7);
        let player = archetype_for_player(world.resource::<ActorRuntime>());
        attach_actor(world, actor, player).unwrap();
        world.remove_resource::<ActorRuntime>();
        assert!(ActorCheckpoint::capture(world).is_err());
    }
}

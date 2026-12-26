//! 固定帧边界的内存检查点与独立的 V1 编码。

mod v1;

use std::collections::{BTreeMap, HashMap};

use bevy::prelude::*;
use game_engine::actor::{ActorInstance, ActorProducerParts, ActorRuntime, WorldParts};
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

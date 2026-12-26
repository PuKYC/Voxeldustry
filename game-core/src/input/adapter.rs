//! `PlayerInput` → ActorMessage 的输入适配层。
//!
//! 输入层不理解角色状态图：它只把边沿/轴/视角翻译成请求。能力是否允许、
//! 动作是否进入执行区、状态回退等全部由 `ActorRuntime` 决定。适配层同时
//! 维护两个仅用于连续性/表现的状态组件：
//! - [`MoveDirection`]：本 tick 原始移动轴；
//! - [`LookDelta`]：本 tick 经视角能力门控的视角增量。
//!
//! `ActorInputCaps` 由 Actor 实例的能力派生，只作为表现侧 `INPUTCAPS` 载荷
//! 的数据源，不再参与输入过滤。

use std::collections::{BTreeMap, HashSet};

use bevy::prelude::*;
use game_engine::actor::{
    ActorEvent, ActorInstance, ActorMessage, ActorProducer, ActorProducerParts, ActorRuntime,
    CapabilityId, ExtensionIdAllocator,
};
use game_engine::identity::StableEntityId;
use game_engine::input::{
    control::{ControlledBy, InputSourceId, LocalPlayer},
    snapshot::PlayerInput,
};

use crate::actor::abilities::cap;
pub use crate::actor::components::{LookDelta, MoveDirection};
use crate::gameplay::death::PendingDespawn;
use crate::input::InputBindingPlan;

/// 表现侧输入能力快照（由 Actor 权限派生）。
///
/// 字段布局对应 `PresentedInputCaps`：`present` 是原型能力位；`available`
/// 是当前有效能力（受状态 block / 死亡 / 故障影响）；`look` 是视角轴开关。
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActorInputCaps {
    pub present: u64,
    pub available: u64,
    pub source: u64,
    pub local: bool,
    pub look: bool,
    pub version: u32,
}

/// 每个输入源一个确定性的 `ActorProducer`（按 `InputSourceId` 稳定分配）。
#[derive(Resource, Default, Debug)]
pub struct ActorInputProducers {
    by_source: BTreeMap<u64, ActorProducer>,
}

impl ActorInputProducers {
    pub(crate) fn to_parts(&self) -> BTreeMap<u64, ActorProducerParts> {
        self.by_source
            .iter()
            .map(|(&source, producer)| (source, producer.to_parts()))
            .collect()
    }

    pub(crate) fn from_parts(
        parts: &BTreeMap<u64, ActorProducerParts>,
        next_producer: u32,
    ) -> Result<Self, String> {
        let mut ids = HashSet::new();
        let mut producers = Self::default();
        for (&source, &part) in parts {
            if part.id >= next_producer || !ids.insert(part.id) {
                return Err(format!(
                    "invalid input producer {} for source {source}",
                    part.id
                ));
            }
            let producer = ActorProducer::from_parts(part).map_err(|e| e.to_string())?;
            producers.by_source.insert(source, producer);
        }
        Ok(producers)
    }

    fn producer(
        &mut self,
        source: InputSourceId,
        allocator: &mut ExtensionIdAllocator,
    ) -> ActorProducer {
        *self
            .by_source
            .entry(source.0)
            .or_insert_with(|| ActorProducer::new(allocator.allocate_producer()))
    }
}

type ControlledInput = (
    Entity,
    &'static PlayerInput,
    &'static ActorInstance,
    Option<&'static mut MoveDirection>,
    Option<&'static mut LookDelta>,
);

/// Dispatch 后读取本 tick 的权限。方向只携带连续量，移动模式由状态机决定。
pub fn apply_input_state(
    runtime: Res<ActorRuntime>,
    mut commands: Commands,
    mut controlled: Query<ControlledInput, (With<ControlledBy>, Without<PendingDespawn>)>,
) {
    for (entity, input, actor, direction, look) in &mut controlled {
        let next_direction = MoveDirection {
            axis: Vec2::new(input.move_x.to_num(), input.move_y.to_num()),
        };
        let next_look = if actor.fault().is_none()
            && !actor.is_dead(&runtime)
            && actor.has_capability(cap::LOOK)
        {
            LookDelta {
                yaw: input.look_yaw,
                pitch: input.look_pitch,
            }
        } else {
            LookDelta::ZERO
        };
        match direction {
            Some(mut direction) => {
                if direction.as_ref() != &next_direction {
                    *direction = next_direction;
                }
            }
            None => {
                commands.entity(entity).insert(next_direction);
            }
        }
        match look {
            Some(mut look) => {
                if *look != next_look {
                    *look = next_look;
                }
            }
            None => {
                commands.entity(entity).insert(next_look);
            }
        }
    }
}

/// 把折叠后的输入翻译成 Actor 请求，必须运行在 `ActorSet::Collect`。
///
/// 每个输入源独立 `ActorProducer`，消息按 `(source, StableEntityId)` 排序生成，
/// 保证跨平台确定性。能力判定交给 Actor；这里只避免无意义的重复事件。
#[allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Bevy 分别注入生产者、控制权变更游标和互斥的输入查询"
)]
pub fn emit_actor_requests(
    plan: Res<InputBindingPlan>,
    runtime: Option<Res<ActorRuntime>>,
    mut allocator: ResMut<ExtensionIdAllocator>,
    mut producers: ResMut<ActorInputProducers>,
    ids: Query<&StableEntityId>,
    actors: Query<(Entity, &ControlledBy, &PlayerInput, &ActorInstance), Without<PendingDespawn>>,
    mut removed: RemovedComponents<ControlledBy>,
    mut lost: Query<
        (
            &mut PlayerInput,
            Option<&mut MoveDirection>,
            Option<&mut LookDelta>,
        ),
        (Without<ControlledBy>, Without<PendingDespawn>),
    >,
    mut messages: MessageWriter<ActorMessage>,
) {
    let Some(runtime) = runtime else {
        return;
    };
    // 未参与持久化的临时实体仍可接收输入，排在有稳定 ID 的实体之后。
    let key = |entity| (ids.get(entity).map_or(u64::MAX, |id| id.0), entity);
    let mut items: Vec<_> = actors.iter().collect();
    items.sort_by_cached_key(|(entity, controlled, ..)| (controlled.source.0, key(*entity)));

    // 仅处理失去控制的边沿，后续 tick 交还给 AI。
    let mut removed: Vec<_> = removed.read().collect();
    removed.sort_by_cached_key(|&entity| key(entity));
    for entity in removed {
        let Ok((mut input, direction, look)) = lost.get_mut(entity) else {
            continue;
        };
        *input = PlayerInput::NONE;
        if let Some(mut d) = direction {
            *d = MoveDirection::ZERO;
        }
        if let Some(mut l) = look {
            *l = LookDelta::ZERO;
        }
        let mut producer = producers.producer(InputSourceId(0), &mut allocator);
        for event in plan.control_loss {
            messages.write(ActorMessage {
                target: entity,
                order: producer.next_order(),
                event,
            });
        }
        producers.by_source.insert(0, producer);
    }

    for (entity, controlled, input, actor) in items {
        let mut producer = producers.producer(controlled.source, &mut allocator);
        let mut emit = |event: ActorEvent| {
            messages.write(ActorMessage {
                target: entity,
                order: producer.next_order(),
                event,
            });
        };

        let wants_move = input.move_x.to_bits() != 0
            || input.move_y.to_bits() != 0
            || input.held & plan.movement != 0;
        if wants_move || actor.movement() == game_engine::actor::MovementIntent::Run {
            emit(if wants_move {
                ActorEvent::Move
            } else {
                ActorEvent::Stop
            });
        }
        plan.emit(input, actor, &runtime, emit);
        producers.by_source.insert(controlled.source.0, producer);
    }
}

type ActorCapsInput = (
    Entity,
    &'static ActorInstance,
    Option<&'static ControlledBy>,
    Has<LocalPlayer>,
    Option<&'static ActorInputCaps>,
);

/// 读取/更新表现用输入能力快照。
pub fn update_actor_input_caps(
    plan: Res<InputBindingPlan>,
    runtime: Option<Res<ActorRuntime>>,
    mut commands: Commands,
    actors: Query<ActorCapsInput>,
) {
    let Some(runtime) = runtime else {
        return;
    };
    let mut items: Vec<_> = actors.iter().collect();
    items.sort_by_key(|(entity, ..)| *entity);
    for (entity, actor, controlled, local, current) in items {
        let next = if let Some(controlled) = controlled {
            let present = plan.present(actor);
            let available = if actor.fault().is_none() && !actor.is_dead(&runtime) {
                plan.available(actor)
            } else {
                0
            };
            let mut next = ActorInputCaps {
                present,
                available,
                source: controlled.source.0,
                local,
                look: actor.fault().is_none()
                    && !actor.is_dead(&runtime)
                    && actor.has_capability(cap::LOOK),
                version: current.map_or(0, |c| c.version),
            };
            if current != Some(&next) {
                next.version = next.version.wrapping_add(1);
            }
            next
        } else {
            ActorInputCaps::default()
        };
        match current {
            Some(current) if *current == next => {}
            Some(_) => {
                commands.entity(entity).insert(next);
            }
            None => {
                if controlled.is_some() {
                    let mut versioned = next;
                    versioned.version = 1;
                    commands.entity(entity).insert(versioned);
                }
            }
        }
    }
}

/// 供 Actor 能力检查复用的 capability id 查询。
pub fn actor_has_capability(runtime: &ActorRuntime, actor: &ActorInstance, name: &str) -> bool {
    runtime
        .capability_id(name)
        .is_some_and(|id| actor.has_capability(id))
}

/// 把能力名翻译成 typed ID（测试/外部工具用）。
pub fn capability_id(runtime: &ActorRuntime, name: &str) -> Option<CapabilityId> {
    runtime.capability_id(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::actions;

    #[test]
    fn input_producers_reject_unallocated_duplicate_and_exhausted_ids() {
        let part = ActorProducer::new(1).to_parts();
        let mut parts = BTreeMap::from([(7, part)]);
        assert!(ActorInputProducers::from_parts(&parts, 1).is_err());
        parts.insert(8, part);
        assert!(ActorInputProducers::from_parts(&parts, 2).is_err());
        parts.remove(&8);
        parts.get_mut(&7).unwrap().sequence = u64::MAX;
        assert!(ActorInputProducers::from_parts(&parts, 2).is_err());
    }

    #[test]
    fn pending_actor_emits_neither_actions_nor_control_loss_requests() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin);
        let world = app.world_mut();
        let player = crate::actor::archetype_for_player(world.resource::<ActorRuntime>());
        let entity = world
            .spawn((
                PendingDespawn,
                ControlledBy {
                    source: InputSourceId(1),
                },
                PlayerInput {
                    pressed: actions::jump_mask(),
                    ..PlayerInput::NONE
                },
            ))
            .id();
        crate::actor::attach_actor(world, entity, player).unwrap();
        let mut cursor = world.resource::<Messages<ActorMessage>>().get_cursor();
        world.run_schedule(FixedUpdate);
        world.entity_mut(entity).remove::<ControlledBy>();
        world.run_schedule(FixedUpdate);
        assert_eq!(cursor.read(world.resource()).count(), 0);
    }

    #[test]
    fn shared_source_and_control_loss_follow_stable_ids() {
        let mut app = App::new();
        app.add_plugins(crate::actor::CoreActorPlugin);
        let world = app.world_mut();
        let player = crate::actor::archetype_for_player(world.resource::<ActorRuntime>());
        let mut entities = [world.spawn_empty().id(), world.spawn_empty().id()];
        entities.sort();
        let [high, low] = entities;
        for (entity, id) in [(high, 9), (low, 2)] {
            world.entity_mut(entity).insert((
                StableEntityId(id),
                ControlledBy {
                    source: InputSourceId(1),
                },
                PlayerInput {
                    pressed: actions::jump_mask(),
                    ..PlayerInput::NONE
                },
            ));
            crate::actor::attach_actor(world, entity, player).unwrap();
        }
        let mut cursor = world.resource::<Messages<ActorMessage>>().get_cursor();
        world.run_schedule(FixedUpdate);
        let targets = |m: &ActorMessage| m.target;
        assert_eq!(
            cursor
                .read(world.resource())
                .map(targets)
                .collect::<Vec<_>>(),
            [low, high]
        );
        for entity in [high, low] {
            world.entity_mut(entity).remove::<ControlledBy>();
        }
        world.run_schedule(FixedUpdate);
        let lost: Vec<_> = cursor.read(world.resource()).map(targets).collect();
        assert_eq!(lost, [low, low, low, low, high, high, high, high]);
    }
}

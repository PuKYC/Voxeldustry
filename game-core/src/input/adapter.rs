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

use std::collections::BTreeMap;

use bevy::prelude::*;
use game_engine::actor::{
    ActorEvent, ActorInstance, ActorMessage, ActorProducer, ActorRuntime, CapabilityId,
    ExtensionIdAllocator,
};
use game_engine::input::{
    actions::ActionMap,
    control::{ControlledBy, InputSourceId, LocalPlayer},
    snapshot::PlayerInput,
};

use crate::actor::abilities::{action_capability, cap};
pub use crate::actor::components::{LookDelta, MoveDirection};
use crate::input::actions::{self, CoreActions};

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

/// Dispatch 后读取本 tick 的权限。方向只携带连续量，移动模式由状态机决定。
pub fn apply_input_state(
    runtime: Res<ActorRuntime>,
    mut commands: Commands,
    mut controlled: Query<
        (
            Entity,
            &PlayerInput,
            &ActorInstance,
            Option<&mut MoveDirection>,
            Option<&mut LookDelta>,
        ),
        With<ControlledBy>,
    >,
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
/// 每个输入源独立 `ActorProducer`，消息按 `(source, entity)` 排序生成，
/// 保证跨平台确定性。能力判定交给 Actor；这里只避免无意义的重复事件。
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn emit_actor_requests(
    runtime: Option<Res<ActorRuntime>>,
    mut allocator: ResMut<ExtensionIdAllocator>,
    mut producers: ResMut<ActorInputProducers>,
    actors: Query<(Entity, &ControlledBy, &PlayerInput, &ActorInstance)>,
    mut removed: RemovedComponents<ControlledBy>,
    mut lost: Query<
        (
            &mut PlayerInput,
            Option<&mut MoveDirection>,
            Option<&mut LookDelta>,
        ),
        Without<ControlledBy>,
    >,
    mut messages: MessageWriter<ActorMessage>,
) {
    let Some(runtime) = runtime else {
        return;
    };
    let mut items: Vec<_> = actors.iter().collect();
    items.sort_by_key(|(entity, controlled, ..)| (controlled.source.0, *entity));

    // 仅处理失去控制的边沿，后续 tick 交还给 AI。
    for entity in removed.read() {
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
        for event in [
            Some(ActorEvent::Stop),
            runtime.custom_event("stand", 0),
            runtime.custom_event("slow", 0),
            runtime.custom_event("drop", 0),
        ]
        .into_iter()
        .flatten()
        {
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
            || input.held & actions::move_mask() != 0;
        if wants_move || actor.movement() == game_engine::actor::MovementIntent::Run {
            emit(if wants_move {
                ActorEvent::Move
            } else {
                ActorEvent::Stop
            });
        }
        for def in CoreActions::table() {
            let bit = 1u64 << (def.channel_bit % actions::MAX_INPUT_CHANNELS);
            let pressed = input.pressed & bit != 0;
            let released = input.released & bit != 0;
            let down = input.held & bit != 0 || (pressed && !released);
            match def.name {
                "jump" if pressed => {
                    if let Some(event) = runtime.custom_event("jump", 0) {
                        emit(event);
                    }
                }
                "crouch" | "sprint" | "glide" => {
                    let (state, off) = match def.name {
                        "crouch" => ("actor.posture.crouch", "stand"),
                        "sprint" => ("actor.pace.fast", "slow"),
                        _ => ("actor.movement.glide", "drop"),
                    };
                    let active = runtime
                        .state_key(state)
                        .is_some_and(|id| actor.is_active(&runtime, id));
                    if active != down {
                        if let Some(event) =
                            runtime.custom_event(if down { def.name } else { off }, 0)
                        {
                            emit(event);
                        }
                    }
                }
                "flight_toggle" if pressed => {
                    let flying = runtime
                        .state_key("actor.movement.fly")
                        .is_some_and(|state| actor.is_active(&runtime, state));
                    emit(if flying {
                        ActorEvent::Land
                    } else {
                        ActorEvent::Fly
                    });
                }
                "attack" if pressed => request(&runtime, &mut emit, "attack"),
                "break_block" if pressed => request(&runtime, &mut emit, "break_block"),
                "place_block" if pressed => request(&runtime, &mut emit, "place_block"),
                "interact" if pressed => request(&runtime, &mut emit, "interact"),
                _ => {}
            }
        }
        producers.by_source.insert(controlled.source.0, producer);
    }
}

fn request(runtime: &ActorRuntime, emit: &mut impl FnMut(ActorEvent), ability: &str) {
    if let Some(event) = runtime.request_ability(ability) {
        emit(event);
    }
}

/// 读取/更新表现用输入能力快照。
pub fn update_actor_input_caps(
    runtime: Option<Res<ActorRuntime>>,
    mut commands: Commands,
    actors: Query<(
        Entity,
        &ActorInstance,
        Option<&ControlledBy>,
        Has<LocalPlayer>,
        Option<&ActorInputCaps>,
    )>,
) {
    let Some(runtime) = runtime else {
        return;
    };
    let mut items: Vec<_> = actors.iter().collect();
    items.sort_by_key(|(entity, ..)| *entity);
    for (entity, actor, controlled, local, current) in items {
        let next = if let Some(controlled) = controlled {
            let present = archetype_caps(actor, &runtime);
            let available = if actor.fault().is_none() && !actor.is_dead(&runtime) {
                effective_action_mask(actor, &runtime)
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

fn effective_action_mask(actor: &ActorInstance, runtime: &ActorRuntime) -> u64 {
    let mut mask = 0u64;
    for def in CoreActions::table() {
        let allowed = match action_capability(def.name) {
            Some(name) => runtime
                .capability_id(name)
                .is_some_and(|capability| actor.has_capability(capability)),
            None => runtime
                .capability_id(def.name)
                .is_some_and(|capability| actor.has_capability(capability)),
        };
        if allowed {
            mask |= 1u64 << (def.channel_bit % actions::MAX_INPUT_CHANNELS);
        }
    }
    mask
}

/// `present` 位来自角色原型的静态能力声明（不计当前状态 block）。
fn archetype_caps(actor: &ActorInstance, runtime: &ActorRuntime) -> u64 {
    let caps = crate::actor::graph::ARCHETYPES
        .iter()
        .find_map(|&(name, grants)| {
            (runtime.archetype_id(name) == Some(actor.view().archetype())).then_some(grants)
        })
        .unwrap_or_default();
    let mut mask = 0u64;
    for def in CoreActions::table() {
        if let Some(cap_name) = action_capability(def.name) {
            if caps.contains(&cap_name) {
                mask |= 1u64 << (def.channel_bit % actions::MAX_INPUT_CHANNELS);
            }
        }
    }
    mask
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

//! 输入系统链骨架。
//!
//! 调度顺序是**显式**的（`.chain()` + 命名 [`super::InputSet`]），因为确定性
//! 边界要求「不依赖并行调度器的不确定顺序」。引擎只负责折叠原始帧、把输入
//! 写到被控实体的 `PlayerInput`、记录历史并派生输入边沿事件；能力判定和玩法
//! 决策由业务层的 ActorRuntime 负责。
//!
//! 1. `advance_simulation_tick` —— 推进逻辑 tick
//! 2. `ingest_raw_input` —— 把暂存区折叠成本 tick 的原始输入
//! 3. `resolve_controlled_entity` —— 输入源 → 被控实体，写 `PlayerInput`
//! 4. `record_input_history` —— 每 tick 一条进 `InputBuffer`
//! 5. `derive_input_events` —— 派生瞬时事件（按下 / 松开）

use std::collections::HashMap;

use bevy::prelude::*;

use crate::identity::{StableEntityId, StableEntityIndex};

use super::actions::{ActionMap, ResolvedActions, MAX_INPUT_CHANNELS};
use super::control::{ControlledBy, ControlsEntity, InputSource, InputSourceId};
use super::events::{InputActionPressed, InputActionReleased};
use super::snapshot::{InputBuffer, PlayerInput};
use super::staging::{InputStaging, TickInput};
use super::SimulationTick;

/// 本 tick 折叠后的原始输入，按输入源索引。
#[derive(Resource, Default, Debug)]
pub struct FoldedInput {
    pub by_source: HashMap<InputSourceId, TickInput>,
}

impl FoldedInput {
    pub fn get(&self, id: InputSourceId) -> Option<&TickInput> {
        self.by_source.get(&id)
    }
}

/// 1. 推进逻辑 tick。
pub fn advance_simulation_tick(mut tick: ResMut<SimulationTick>) {
    tick.0 = tick.0.wrapping_add(1);
}

/// 2. 把暂存区折叠成本 tick 的原始输入（每个输入源一份）。
pub fn ingest_raw_input(
    staging: Res<InputStaging>,
    sources: Query<&InputSource>,
    mut folded: ResMut<FoldedInput>,
) {
    folded.by_source.clear();
    for source in &sources {
        if let Some(tick_input) = staging.take_for_tick(source.id) {
            folded.by_source.insert(source.id, tick_input);
        }
    }
}

/// 3. 输入源 → 被控实体。
///
/// 通过 [`StableEntityIndex`] 做 `StableEntityId → Entity` 解析，
/// 因此「附身傀儡」只要改 `ControlsEntity.target` 即可。
pub fn resolve_controlled_entity(
    folded: Res<FoldedInput>,
    sources: Query<(&InputSource, &ControlsEntity)>,
    index: Res<StableEntityIndex>,
    mut targets: Query<(&ControlledBy, &mut PlayerInput)>,
) {
    // A stale or broken binding must never replay the previous edge or look delta.
    for (_, mut input) in &mut targets {
        *input = PlayerInput::NONE;
    }
    for (source, controls) in &sources {
        let Some(tick_input) = folded.get(source.id) else {
            continue;
        };
        let Some(entity) = index.entity(controls.target) else {
            continue;
        };
        let Ok((owner, mut input)) = targets.get_mut(entity) else {
            continue;
        };
        if owner.source == source.id {
            *input = tick_input.to_player_input();
        }
    }
}

/// 4. 每 tick 记录一条输入历史（供回滚重放）。
pub fn record_input_history(
    tick: Res<SimulationTick>,
    mut query: Query<(&PlayerInput, &mut InputBuffer)>,
) {
    for (input, mut buffer) in &mut query {
        buffer.push(tick.0, *input);
    }
}

/// 5. 派生瞬时事件（按下 / 松开）。
///
/// 具体游戏若有额外语义事件，在业务层的适配系统里发布。
pub fn derive_input_events<A: ActionMap>(
    resolved_actions: Option<Res<ResolvedActions>>,
    tick: Res<SimulationTick>,
    query: Query<(&StableEntityId, &PlayerInput)>,
    mut pressed_writer: MessageWriter<InputActionPressed>,
    mut released_writer: MessageWriter<InputActionReleased>,
) {
    // 装配过动作表就用它（含 mod 动作），否则回退到编译期表 A。
    let resolved_actions = resolved_actions.as_deref();
    let mut pressed_msgs = Vec::new();
    let mut released_msgs = Vec::new();

    for (id, input) in &query {
        for bit in 0..MAX_INPUT_CHANNELS {
            let bit_mask = 1u64 << bit;
            let action = match resolved_actions {
                Some(resolved_actions) => resolved_actions.action_of_bit(bit),
                None => A::action_of_bit(bit),
            };
            let Some(action) = action else {
                continue;
            };

            if input.pressed & bit_mask != 0 {
                pressed_msgs.push(InputActionPressed {
                    entity: *id,
                    action,
                    tick: tick.0,
                });
            }

            if input.released & bit_mask != 0 {
                released_msgs.push(InputActionReleased {
                    entity: *id,
                    action,
                    tick: tick.0,
                });
            }
        }
    }

    if !pressed_msgs.is_empty() {
        pressed_writer.write_batch(pressed_msgs);
    }
    if !released_msgs.is_empty() {
        released_writer.write_batch(released_msgs);
    }
}

/// 被控实体上输入管线需要的组件：本 tick 输入与历史缓冲。
type ControlledInputsData = (Entity, Has<PlayerInput>, Has<InputBuffer>);

/// 确保被控实体带着输入管线需要的组件。
///
/// 放在 `Update`（不是 `FixedPreUpdate`）：新生成的实体最迟下一帧就能拿到组件。
pub fn ensure_input_components(
    mut commands: Commands,
    query: Query<ControlledInputsData, With<ControlledBy>>,
) {
    for (entity, has_input, has_buffer) in &query {
        if !has_input {
            commands.entity(entity).insert(PlayerInput::default());
        }
        if !has_buffer {
            commands.entity(entity).insert(InputBuffer::default());
        }
    }
}

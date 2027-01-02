//! 输入层（业务侧装配）。
//!
//! 机制在 `game_engine::input`；本模块提供本游戏的动作表（`actions`）
//! 与到 ActorRuntime 的请求适配（`adapter`），并用 [`GameInputPlugin`] 装配。
//!
//! **铁律**：Godot 侧出现的每一个类型都能从本模块（或其重导出）取得；
//! Godot 不做能力过滤，也不把按键映射成玩法语义。输入层只产出
//! `PlayerInput` / 输入事件 / Actor 请求，不决定角色行为。

pub mod actions;
pub mod adapter;
mod bindings;
pub mod protocol;
pub use bindings::InputBindingPlan;
pub use protocol::{
    decode_input_frame, encode_input_frame, DecodedInputFrame, InputFrameBatch, InputFrameError,
};

// 面向 FFI 的有意重导出：godot-client-ext 只依赖 game-core。
pub use game_engine::input::{control, events, raw, snapshot, staging, ReadOnlySession};

pub use actions::{
    action_of_bit, action_of_name, action_table_snapshot, all_actions_mask, attack_mask,
    break_block_mask, channel_bit_of, channel_of_action, flight_mask, glide_mask, input_channels,
    interact_mask, jump_mask, mask_of_name, mask_of_names, move_mask, name_of_bit,
    place_block_mask, sprint_mask, ActionDef, ActionId, ActionMap, ChannelMask, CoreActions,
    InputChannelDef, ACTION_TABLE, ATTACK_ACTIONS, BREAK_BLOCK_ACTIONS, FLIGHT_ACTIONS,
    GLIDE_ACTIONS, INPUT_CHANNEL_TABLE, INTERACT_ACTIONS, JUMP_ACTIONS, MOVE_ACTIONS,
    PLACE_BLOCK_ACTIONS, SPRINT_ACTIONS,
};
pub use adapter::{
    actor_has_capability, capability_id, ActorInputCaps, ActorInputProducers, LookDelta,
    MoveDirection,
};
pub(crate) use game_engine::input::{InteractRequest, SimulationTick};

use bevy::prelude::*;

/// 本游戏的输入装配插件：动作表 + Actor 请求适配 + 交互请求 + 能力回传。
pub struct GameInputPlugin;

impl Plugin for GameInputPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(game_engine::input::InputPlugin::<actions::CoreActions>::default());
        if app
            .world()
            .get_resource::<bevy::ecs::message::Messages<InteractRequest>>()
            .is_none()
        {
            app.add_message::<InteractRequest>();
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use game_engine::input::control::InputSourceId;
    use game_engine::input::raw::RawInputFrame;
    use game_engine::input::staging::InputStaging;
    use game_engine::math::FixedPoint;

    #[test]
    fn staging_to_player_input_is_deterministic() {
        let staging = InputStaging::new();
        let source = InputSourceId(1);

        let (frame, unknown) = RawInputFrame::from_names::<CoreActions>(
            ["move_forward", "jump"],
            ["jump"],
            [],
            (1.0, 0.0),
            (0.0, 0.0),
            1,
            500,
        );
        assert!(unknown.is_empty());

        staging.submit(source, frame);
        let tick = staging.take_for_tick(source).expect("输入源应已注册");
        let input = tick.to_player_input();

        assert_eq!(
            input.held,
            mask_of_name("move_forward").unwrap() | mask_of_name("jump").unwrap()
        );
        assert_eq!(input.pressed, mask_of_name("jump").unwrap());
        assert_eq!(input.move_x, FixedPoint::from_num(1));
        assert_eq!(input.move_y, FixedPoint::from_num(0));
        assert_eq!(staging.render_clock_ms(), 500);
    }
}

//! 输入适配层写入、玩法层读取的角色输入状态组件。
//!
//! 决策在 `ActorRuntime`；这些组件只承载状态机本身不关心的连续量：
//! - [`MoveDirection`]：本 tick 原始移动轴；
//! - [`LookDelta`]：本 tick 的视角增量。

use bevy::prelude::*;
use game_engine::math::FixedPoint;

/// 本 tick 的移动方向轴（x = 右，y = 前；语义与 `PlayerInput` 一致）。
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct MoveDirection {
    pub axis: Vec2,
}

impl MoveDirection {
    pub const ZERO: Self = Self { axis: Vec2::ZERO };

    #[inline]
    pub fn is_zero(self) -> bool {
        self.axis.x == 0.0 && self.axis.y == 0.0
    }
}

/// 本 tick 的视角增量（定点数，单位同 `PlayerInput::look_*`）。
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LookDelta {
    pub yaw: FixedPoint,
    pub pitch: FixedPoint,
}

impl LookDelta {
    pub const ZERO: Self = Self {
        yaw: FixedPoint::from_bits(0),
        pitch: FixedPoint::from_bits(0),
    };

    #[inline]
    pub fn is_zero(self) -> bool {
        self.yaw == FixedPoint::from_bits(0) && self.pitch == FixedPoint::from_bits(0)
    }
}

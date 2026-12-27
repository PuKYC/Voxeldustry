//! 角色能力常量、状态回调与跳跃信号。

use bevy::prelude::*;
use game_engine::actor::{AbilitySpec, AbilityTemplate, ActionArgs, ActionWriter, MovementIntent};

/// 能力声明顺序（与 [`crate::actor::graph`] 中 `.capability(...)` 顺序一致）。
pub mod cap {
    use game_engine::actor::CapabilityId;

    pub const WALK: CapabilityId = CapabilityId::from_raw(0);
    pub const SPRINT: CapabilityId = CapabilityId::from_raw(1);
    pub const CROUCH: CapabilityId = CapabilityId::from_raw(2);
    pub const JUMP: CapabilityId = CapabilityId::from_raw(3);
    pub const GLIDE: CapabilityId = CapabilityId::from_raw(4);
    pub const FLIGHT: CapabilityId = CapabilityId::from_raw(5);
    pub const SWIM: CapabilityId = CapabilityId::from_raw(6);
    pub const ATTACK: CapabilityId = CapabilityId::from_raw(7);
    pub const BREAK_BLOCK: CapabilityId = CapabilityId::from_raw(8);
    pub const PLACE_BLOCK: CapabilityId = CapabilityId::from_raw(9);
    pub const INTERACT: CapabilityId = CapabilityId::from_raw(10);
    pub const STUN: CapabilityId = CapabilityId::from_raw(11);
    pub const ROOTED: CapabilityId = CapabilityId::from_raw(12);
    pub const LOOK: CapabilityId = CapabilityId::from_raw(13);
}

/// 能力名字（声明顺序即 typed ID 顺序）。
pub const CAPABILITIES: &[&str] = &[
    "walk",
    "sprint",
    "crouch",
    "jump",
    "glide",
    "flight",
    "swim",
    "attack",
    "break_block",
    "place_block",
    "interact",
    "stun",
    "rooted",
    "look",
];

/// 输入动作名 → 能力名；用于输入适配器把能力位映射回动作表。
pub fn action_capability(action_name: &str) -> Option<&'static str> {
    match action_name {
        "move_forward" | "move_back" | "move_left" | "move_right" => Some("walk"),
        "jump" => Some("jump"),
        "glide" => Some("glide"),
        "flight_toggle" => Some("flight"),
        "interact" => Some("interact"),
        "attack" => Some("attack"),
        "break_block" => Some("break_block"),
        "place_block" => Some("place_block"),
        "sprint" => Some("sprint"),
        "crouch" => Some("crouch"),
        _ => None,
    }
}

/// 瞬间动作技能规格（均在执行阶段立即结束，产生 `ActionExecuted`）。
pub const fn instant_ability() -> AbilitySpec {
    AbilitySpec {
        template: AbilityTemplate::Instant,
        preparation: std::time::Duration::ZERO,
        execution: std::time::Duration::ZERO,
        recovery: std::time::Duration::ZERO,
    }
}

/// 供状态图构造与定义身份共同使用的有序技能表。
///
/// 顺序就是 `AbilityId` 的稳定编号；增删、重排或修改规格时必须同步提升
/// [`crate::actor::graph::ACTOR_SEMANTICS_VERSION`]。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ActorAbilityDefinition {
    pub name: &'static str,
    pub requires: &'static [&'static str],
    pub spec: AbilitySpec,
}

pub(crate) const ABILITIES: &[ActorAbilityDefinition] = &[
    ActorAbilityDefinition {
        name: "attack",
        requires: &["attack"],
        spec: instant_ability(),
    },
    ActorAbilityDefinition {
        name: "break_block",
        requires: &["break_block"],
        spec: instant_ability(),
    },
    ActorAbilityDefinition {
        name: "place_block",
        requires: &["place_block"],
        spec: instant_ability(),
    },
    ActorAbilityDefinition {
        name: "interact",
        requires: &["interact"],
        spec: instant_ability(),
    },
];

/// 跳跃意图通过 `ActorEffect::Signal` 发布，独立于战斗动作区。
pub const JUMP_SIGNAL: u64 = 0x4A55_4D50; // "JUMP"

pub fn movement_idle(
    _: &ActionArgs<'_>,
    writer: &mut ActionWriter<'_, '_>,
) -> Result<(), &'static str> {
    writer.movement(MovementIntent::Idle);
    Ok(())
}

pub fn movement_run(
    _: &ActionArgs<'_>,
    writer: &mut ActionWriter<'_, '_>,
) -> Result<(), &'static str> {
    writer.movement(MovementIntent::Run);
    Ok(())
}

pub fn movement_fly(
    _: &ActionArgs<'_>,
    writer: &mut ActionWriter<'_, '_>,
) -> Result<(), &'static str> {
    writer.movement(MovementIntent::Fly);
    Ok(())
}

pub fn movement_swim(
    _: &ActionArgs<'_>,
    writer: &mut ActionWriter<'_, '_>,
) -> Result<(), &'static str> {
    writer.movement(MovementIntent::Swim);
    Ok(())
}

/// 跳跃守卫：必须有 `jump` 能力。跳跃不占用共享技能执行区，因此可与攻击并存。
pub fn jump_guard(args: &ActionArgs<'_>, _: u64) -> bool {
    args.has_capability(cap::JUMP)
}

/// 跳跃转换动作：只发布一个一次性信号，由物理玩家系统消费。
pub fn jump_signal(
    _: &ActionArgs<'_>,
    writer: &mut ActionWriter<'_, '_>,
) -> Result<(), &'static str> {
    writer.signal(JUMP_SIGNAL);
    Ok(())
}

/// 便于状态图测试引用内置事件列表。
pub const BUILTIN_EVENTS: &[&str] = &[
    "move",
    "stop",
    "fly",
    "land",
    "swim",
    "water.exit",
    "ability.request",
    "ability.phase",
    "ability.finish",
    "actor.die",
    "actor.revive",
];

pub const CUSTOM_EVENTS: &[&str] = &[
    "crouch", "stand", "sprint", "slow", "glide", "drop", "jump", "stun", "unstun", "root",
    "unroot",
];

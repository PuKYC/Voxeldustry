//! 本游戏的角色状态图定义与角色原型。

use game_engine::actor::{
    AbilityBuilder, ActorBuilder, ActorRuntime, ArchetypeBuilder, BuildError, MovementModifiers,
    StateBuilder, TransitionBuilder,
};

use super::abilities::{
    jump_guard, jump_signal, movement_fly, movement_idle, movement_run, movement_swim, ABILITIES,
    BUILTIN_EVENTS, CAPABILITIES, CUSTOM_EVENTS,
};

/// Actor 原生语义版本。每次改变状态、转换、守卫、动作、顺序或回调实现都必须提升。
pub(crate) const ACTOR_SEMANTICS_VERSION: u32 = 1;
pub(crate) const MACHINE_ID: &str = "actor";

/// 状态声明顺序，即 `StateKey` 的稳定编号；修改状态图时必须同步并提升语义版本。
pub(crate) const STATE_ORDER: &[&str] = &[
    "actor",
    "actor.alive",
    "actor.dead",
    "actor.movement",
    "actor.movement.idle",
    "actor.movement.run",
    "actor.movement.fly",
    "actor.movement.swim",
    "actor.posture",
    "actor.posture.standing",
    "actor.posture.crouch",
    "actor.pace",
    "actor.pace.normal",
    "actor.pace.fast",
    "actor.movement.glide",
    "actor.stun",
    "actor.stun.normal",
    "actor.stun.stunned",
    "actor.root",
    "actor.root.free",
    "actor.root.held",
    "actor.action",
    "actor.action.none",
    "actor.action.executing",
    "actor.jump",
    "actor.jump.ready",
];

/// 本游戏角色原型名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorArchetype {
    Player,
    StreamedPlayer,
    Npc,
    Fish,
}

impl ActorArchetype {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Player => "player",
            Self::StreamedPlayer => "streamed_player",
            Self::Npc => "npc",
            Self::Fish => "fish",
        }
    }
}

/// 解析能力 typed ID（按 `CAPABILITIES` 声明顺序稳定）。
pub fn capability_id(
    runtime: &ActorRuntime,
    name: &str,
) -> Option<game_engine::actor::CapabilityId> {
    runtime.capability_id(name)
}

/// 构造完整状态图。声明顺序是能力 typed ID 契约，修改时必须同步 `abilities::cap`。
pub fn build_runtime() -> Result<ActorRuntime, BuildError> {
    let mut builder = ActorBuilder::new(MACHINE_ID);
    for name in CAPABILITIES {
        builder = builder.capability(*name);
    }
    for name in BUILTIN_EVENTS.iter().chain(CUSTOM_EVENTS) {
        builder = builder.event(*name);
    }
    for def in ABILITIES {
        let ability =
            AbilityBuilder::new(def.name, def.spec).requires(def.requires.iter().copied());
        builder = builder.ability(ability);
    }
    builder = builder
        // Structural states.
        .state(StateBuilder::compound("actor", "actor.alive"))
        .state(StateBuilder::parallel("actor.alive").parent("actor"))
        .state(
            StateBuilder::atomic("actor.dead")
                .parent("actor")
                .entry(movement_idle),
        )
        // Movement region.
        .state(
            StateBuilder::compound("actor.movement", "actor.movement.idle").parent("actor.alive"),
        )
        .state(
            StateBuilder::atomic("actor.movement.idle")
                .parent("actor.movement")
                .entry(movement_idle),
        )
        .state(
            StateBuilder::atomic("actor.movement.run")
                .parent("actor.movement")
                .requires(["walk"])
                .fallback("actor.movement.idle")
                .entry(movement_run),
        )
        .state(
            StateBuilder::atomic("actor.movement.fly")
                .parent("actor.movement")
                .requires(["flight"])
                .fallback("actor.movement.idle")
                .entry(movement_fly)
                .exit(movement_idle),
        )
        .state(
            StateBuilder::atomic("actor.movement.swim")
                .parent("actor.movement")
                .requires(["swim"])
                .fallback("actor.movement.idle")
                .entry(movement_swim),
        )
        // Posture region.
        .state(
            StateBuilder::compound("actor.posture", "actor.posture.standing").parent("actor.alive"),
        )
        .state(StateBuilder::atomic("actor.posture.standing").parent("actor.posture"))
        .state(
            StateBuilder::atomic("actor.posture.crouch")
                .parent("actor.posture")
                .requires(["crouch"])
                .fallback("actor.posture.standing")
                .modifiers(speed(0.8)),
        )
        .state(StateBuilder::compound("actor.pace", "actor.pace.normal").parent("actor.alive"))
        .state(StateBuilder::atomic("actor.pace.normal").parent("actor.pace"))
        .state(
            StateBuilder::atomic("actor.pace.fast")
                .parent("actor.pace")
                .requires(["sprint", "walk"])
                .fallback("actor.pace.normal")
                .modifiers(speed(1.5)),
        )
        .state(
            StateBuilder::atomic("actor.movement.glide")
                .parent("actor.movement")
                .requires(["glide"])
                .fallback("actor.movement.idle")
                .entry(movement_fly),
        )
        // Stun / root permission regions modeled as optional states.
        .state(StateBuilder::compound("actor.stun", "actor.stun.normal").parent("actor.alive"))
        .state(StateBuilder::atomic("actor.stun.normal").parent("actor.stun"))
        .state(
            StateBuilder::atomic("actor.stun.stunned")
                .parent("actor.stun")
                .requires(["stun"])
                .fallback("actor.stun.normal")
                .blocks([
                    "walk",
                    "sprint",
                    "flight",
                    "swim",
                    "glide",
                    "jump",
                    "attack",
                    "break_block",
                    "place_block",
                ]),
        )
        .state(StateBuilder::compound("actor.root", "actor.root.free").parent("actor.alive"))
        .state(StateBuilder::atomic("actor.root.free").parent("actor.root"))
        .state(
            StateBuilder::atomic("actor.root.held")
                .parent("actor.root")
                .requires(["rooted"])
                .fallback("actor.root.free")
                .blocks(["walk", "sprint", "flight", "swim", "glide"]),
        )
        // Shared executing-ability region (combat actions).
        .state(StateBuilder::compound("actor.action", "actor.action.none").parent("actor.alive"))
        .state(StateBuilder::atomic("actor.action.none").parent("actor.action"))
        .state(
            StateBuilder::atomic("actor.action.executing")
                .parent("actor.action")
                .fallback("actor.action.none")
                .executes_ability(true),
        )
        // Jump region: independent parallel state, signal-only, can coexist with combat.
        .state(StateBuilder::compound("actor.jump", "actor.jump.ready").parent("actor.alive"))
        .state(StateBuilder::atomic("actor.jump.ready").parent("actor.jump"))
        // Movement transitions.
        .transition(
            TransitionBuilder::event("move.start", "actor.movement.idle", "move")
                .target("actor.movement.run"),
        )
        .transition(
            TransitionBuilder::event("move.stop", "actor.movement.run", "stop")
                .target("actor.movement.idle"),
        )
        .transition(
            TransitionBuilder::event("flight.start", "actor.movement", "fly")
                .target("actor.movement.fly"),
        )
        .transition(
            TransitionBuilder::event("flight.land", "actor.movement.fly", "land")
                .target("actor.movement.idle"),
        )
        .transition(
            TransitionBuilder::event("swim.start", "actor.movement", "swim")
                .target("actor.movement.swim"),
        )
        .transition(
            TransitionBuilder::event("swim.stop", "actor.movement.swim", "water.exit")
                .target("actor.movement.idle"),
        )
        // Posture transitions.
        .transition(
            TransitionBuilder::event("posture.crouch", "actor.posture.standing", "crouch")
                .target("actor.posture.crouch"),
        )
        .transition(
            TransitionBuilder::event("posture.stand", "actor.posture.crouch", "stand")
                .target("actor.posture.standing"),
        )
        .transition(
            TransitionBuilder::event("pace.start", "actor.pace.normal", "sprint")
                .target("actor.pace.fast"),
        )
        .transition(
            TransitionBuilder::event("pace.stop", "actor.pace.fast", "slow")
                .target("actor.pace.normal"),
        )
        .transition(
            TransitionBuilder::event("glide.start", "actor.movement", "glide")
                .target("actor.movement.glide"),
        )
        .transition(
            TransitionBuilder::event("glide.stop", "actor.movement.glide", "drop")
                .target("actor.movement.idle"),
        )
        // Status transitions.
        .transition(
            TransitionBuilder::event("status.stun", "actor.stun.normal", "stun")
                .target("actor.stun.stunned"),
        )
        .transition(
            TransitionBuilder::event("status.unstun", "actor.stun.stunned", "unstun")
                .target("actor.stun.normal"),
        )
        .transition(
            TransitionBuilder::event("status.root", "actor.root.free", "root")
                .target("actor.root.held"),
        )
        .transition(
            TransitionBuilder::event("status.unroot", "actor.root.held", "unroot")
                .target("actor.root.free"),
        )
        // Ability transitions.
        .transition(
            TransitionBuilder::event("ability.start", "actor.action.none", "ability.request")
                .target("actor.action.executing"),
        )
        .transition(TransitionBuilder::event(
            "ability.repeat",
            "actor.action.executing",
            "ability.request",
        ))
        .transition(TransitionBuilder::event(
            "ability.phase",
            "actor.action.executing",
            "ability.phase",
        ))
        .transition(
            TransitionBuilder::event("ability.finish", "actor.action.executing", "ability.finish")
                .target("actor.action.none"),
        )
        // Jump action: no state change, guarded by jump capability.
        .transition(
            TransitionBuilder::event("jump.signal", "actor.jump.ready", "jump")
                .guard(jump_guard, 0)
                .action(jump_signal),
        )
        // Lifecycle (exactly one pair).
        .transition(
            TransitionBuilder::event("lifecycle.die", "actor.alive", "actor.die")
                .target("actor.dead"),
        )
        .transition(
            TransitionBuilder::event("lifecycle.revive", "actor.dead", "actor.revive")
                .target("actor.alive"),
        );
    for &(name, grants) in ARCHETYPES {
        builder = builder.archetype(
            ArchetypeBuilder::new(name)
                .grant_capabilities(grants.iter().copied())
                .grant_states(OPTIONAL_STATES.iter().copied()),
        );
    }
    builder.build()
}

pub(crate) const ARCHETYPES: &[(&str, &[&str])] = &[
    ("player", CAPABILITIES),
    (
        "streamed_player",
        &["walk", "jump", "stun", "rooted", "look"],
    ),
    (
        "npc",
        &[
            "walk", "sprint", "jump", "attack", "interact", "stun", "rooted", "look",
        ],
    ),
    ("fish", &["swim", "stun", "rooted", "look"]),
];

pub(crate) const OPTIONAL_STATES: &[&str] = &[
    "actor.movement.run",
    "actor.pace.fast",
    "actor.movement.glide",
    "actor.movement.fly",
    "actor.movement.swim",
    "actor.posture.crouch",
    "actor.stun.stunned",
    "actor.root.held",
    "actor.action.executing",
];

fn speed(speed_multiplier: f32) -> MovementModifiers {
    MovementModifiers {
        speed_multiplier,
        ..Default::default()
    }
}

/// 构造并插入 `ActorRuntime`；状态图无效属于编程错误，直接 panic。
pub fn runtime() -> ActorRuntime {
    build_runtime().expect("voxeldustry actor runtime must be valid")
}

pub fn archetype_for_player(runtime: &ActorRuntime) -> game_engine::actor::ArchetypeId {
    runtime
        .archetype_id("player")
        .expect("player archetype exists")
}

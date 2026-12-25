//! 攻击 / 战斗动作对 ActorEffects 的消费辅助。
//!
//! 本游戏当前没有独立的伤害攻击结算；攻击语义由 Actor 动作产生 `ActionExecuted`，
//! 之后的命中 / 伤害系统只需复用这里的执行判定，不再轮询会立即结束的
//! `ActorInstance::action()`。

use bevy::prelude::*;
use game_engine::actor::{ActorEffect, ActorEffects, ActorRuntime};

/// 攻击进入执行阶段的通知。命中和伤害由战斗规则决定。
#[derive(Message, Clone, Copy, Debug)]
pub struct AttackExecuted {
    pub actor: Entity,
}

pub(super) fn publish_attacks(
    runtime: Res<ActorRuntime>,
    effects: Res<ActorEffects>,
    pending: Query<(), With<super::death::PendingDespawn>>,
    mut out: MessageWriter<AttackExecuted>,
) {
    let Some(attack) = runtime.ability_id("attack") else {
        return;
    };
    for &(actor, effect) in effects.effects() {
        if !pending.contains(actor)
            && matches!(effect, ActorEffect::ActionExecuted(intent) if intent.ability == attack)
        {
            out.write(AttackExecuted { actor });
        }
    }
}

/// 本 tick 该实体是否执行了名为 `ability` 的动作（`ActionExecuted` 一次性通知）。
pub(crate) fn executed_ability(
    effects: &ActorEffects,
    runtime: &ActorRuntime,
    entity: Entity,
    ability: &str,
) -> bool {
    let Some(id) = runtime.ability_id(ability) else {
        return false;
    };
    effects.effects().iter().any(|&(target, effect)| {
        target == entity
            && matches!(effect, ActorEffect::ActionExecuted(intent) if intent.ability == id)
    })
}

//! 交互请求：把 Actor 的 `interact` 瞬间动作转为对外 `InteractRequest`。
//!
//! 输入层只发技能请求；Actor 在 Dispatch 后产生 `ActionExecuted`，这里负责
//! 发布语义交互消息。目标仍由后续玩法系统按视线 / 范围查询决定。

use bevy::prelude::*;
use game_engine::actor::{ActorEffect, ActorEffects, ActorRuntime};
use game_engine::identity::StableEntityId;
use game_engine::input::events::{InteractRequest, NO_TARGET};
use game_engine::input::SimulationTick;

use crate::input::actions;

#[allow(clippy::type_complexity)]
pub fn interaction_request_system(
    effects: Option<Res<ActorEffects>>,
    runtime: Option<Res<ActorRuntime>>,
    tick: Option<Res<SimulationTick>>,
    actors: Query<&StableEntityId, Without<super::death::PendingDespawn>>,
    mut writer: MessageWriter<InteractRequest>,
) {
    let (Some(effects), Some(runtime)) = (effects, runtime) else {
        return;
    };
    let Some(interact) = runtime.ability_id("interact") else {
        return;
    };
    let Some(action) = actions::action_of_name("interact") else {
        return;
    };
    let tick = tick.map_or(0, |tick| tick.0);
    let mut out = Vec::new();
    for &(entity, effect) in effects.effects() {
        if let ActorEffect::ActionExecuted(intent) = effect {
            if intent.ability == interact {
                if let Ok(actor) = actors.get(entity) {
                    out.push(InteractRequest {
                        actor: *actor,
                        target: NO_TARGET,
                        action,
                        tick,
                    });
                }
            }
        }
    }
    if !out.is_empty() {
        writer.write_batch(out);
    }
}

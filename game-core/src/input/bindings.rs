//! 在动作位冻结后解析一次 Actor 目标。运行期不再查动作名、事件名或状态路径。
use std::collections::BTreeMap;

use bevy::prelude::*;
use game_engine::{
    actor::{ActorEvent, ActorInstance, ActorRuntime, ArchetypeId, CapabilityId, StateKey},
    input::{PlayerInput, ResolvedActions},
};

use super::actions::{ActionDef, ACTION_TABLE, MOVE_ACTIONS};
use crate::{
    actor::{abilities::action_capability, graph::ARCHETYPES},
    package::{InputPackages, InputTrigger},
};

#[derive(Clone, Debug)]
enum Request {
    Edge(InputTrigger, ActorEvent),
    Hold(StateKey, ActorEvent, ActorEvent),
    Flight(StateKey),
}

#[derive(Resource, Clone, Debug)]
pub struct InputBindingPlan {
    fingerprint: [u8; 32],
    pub(super) movement: u64,
    pub(super) control_loss: [ActorEvent; 4],
    requests: Vec<(u64, Request)>,
    caps: Vec<(u64, CapabilityId)>,
    present: Vec<(ArchetypeId, u64)>,
}

// 仅公开输入请求，状态异常、死亡复活、技能阶段等内部事件不可由玩家发送。
fn event(runtime: &ActorRuntime, name: &str) -> Result<ActorEvent, String> {
    let builtin = |target| runtime.event_id(name).map(|_| target);
    let target = match name {
        "move" => builtin(ActorEvent::Move),
        "stop" => builtin(ActorEvent::Stop),
        "fly" => builtin(ActorEvent::Fly),
        "land" => builtin(ActorEvent::Land),
        "jump" | "crouch" | "stand" | "sprint" | "slow" | "glide" | "drop" => {
            runtime.custom_event(name, 0)
        }
        _ => None,
    };
    target.ok_or_else(|| format!("未知或不可绑定的 Actor event: {name}"))
}

impl InputBindingPlan {
    pub fn compile(
        actions: &ResolvedActions,
        packages: &World,
        runtime: &ActorRuntime,
    ) -> Result<Self, String> {
        Self::from_table(actions.table(), packages, runtime)
    }

    /// 独立安装 CoreActorPlugin 的场景可以没有 Mods。
    pub(crate) fn standalone(world: &World) -> Result<Self, String> {
        let table = world
            .get_resource::<ResolvedActions>()
            .map_or(ACTION_TABLE, ResolvedActions::table);
        Self::from_table(table, world, world.resource::<ActorRuntime>())
    }

    fn from_table(
        table: &[ActionDef],
        world: &World,
        runtime: &ActorRuntime,
    ) -> Result<Self, String> {
        let mut custom = BTreeMap::new();
        if let Some(packages) = world.get_resource::<InputPackages>() {
            for (package, bindings) in &packages.0 {
                for binding in bindings {
                    let name = binding.action.as_str();
                    if !package.actions.contains(&name) || !table.iter().any(|d| d.name == name) {
                        return Err(format!("{}: input_bindings 未声明动作 {name}", package.id));
                    }
                    if custom.insert(name, binding).is_some() {
                        return Err(format!("{}: input_bindings 重复动作 {name}", package.id));
                    }
                }
            }
        }
        // 内置语义变化时提升版本。动作编号和名称已由 GameDefinition 单独覆盖。
        let bytes = serde_json::to_vec(&("core-input-v1", &custom)).map_err(|e| e.to_string())?;
        event(runtime, "move")?;
        let mut plan = Self {
            fingerprint: *blake3::hash(&bytes).as_bytes(),
            movement: 0,
            control_loss: [
                event(runtime, "stop")?,
                event(runtime, "stand")?,
                event(runtime, "slow")?,
                event(runtime, "drop")?,
            ],
            requests: Vec::new(),
            caps: Vec::new(),
            present: Vec::new(),
        };
        for &(name, _) in ARCHETYPES {
            let id = runtime
                .archetype_id(name)
                .ok_or_else(|| format!("未知角色原型 {name}"))?;
            plan.present.push((id, 0));
        }
        for def in table {
            let name = def.name;
            let bit = 1u64
                .checked_shl(def.channel_bit)
                .ok_or_else(|| format!("动作位越界 {name}"))?;
            let state = |path: &str| {
                runtime
                    .state_key(path)
                    .ok_or_else(|| format!("{name}: 未知状态 {path}"))
            };
            let ability = |target: &str| {
                runtime
                    .request_ability(target)
                    .ok_or_else(|| format!("{name}: 未知 Actor ability: {target}"))
            };
            let hold = |path, off| -> Result<Request, String> {
                Ok(Request::Hold(
                    state(path)?,
                    event(runtime, name)?,
                    event(runtime, off)?,
                ))
            };
            let mut capability = action_capability(name);
            let request = match name {
                n if MOVE_ACTIONS.contains(&n) => {
                    plan.movement |= bit;
                    None
                }
                "jump" => Some(Request::Edge(InputTrigger::Pressed, event(runtime, name)?)),
                "crouch" => Some(hold("actor.posture.crouch", "stand")?),
                "sprint" => Some(hold("actor.pace.fast", "slow")?),
                "glide" => Some(hold("actor.movement.glide", "drop")?),
                "flight_toggle" => {
                    event(runtime, "fly")?;
                    event(runtime, "land")?;
                    Some(Request::Flight(state("actor.movement.fly")?))
                }
                "attack" | "break_block" | "place_block" | "interact" => {
                    Some(Request::Edge(InputTrigger::Pressed, ability(name)?))
                }
                _ => {
                    let Some(binding) = custom.get(name) else {
                        continue;
                    };
                    capability = binding.capability.as_deref();
                    let target = match (binding.event.as_deref(), binding.ability.as_deref()) {
                        (Some(target), None) => {
                            event(runtime, target).map_err(|e| format!("{name}: {e}"))?
                        }
                        (None, Some(target)) => ability(target)?,
                        _ => return Err(format!("{name}: 必须指定 event 或 ability 其中之一")),
                    };
                    Some(Request::Edge(binding.trigger, target))
                }
            };
            if let Some(request) = request {
                plan.requests.push((bit, request));
            }
            if let Some(cap) = capability {
                let id = runtime
                    .capability_id(cap)
                    .ok_or_else(|| format!("{name}: 未知 capability: {cap}"))?;
                plan.caps.push((bit, id));
                for ((_, present), (_, grants)) in plan.present.iter_mut().zip(ARCHETYPES) {
                    if grants.contains(&cap) {
                        *present |= bit;
                    }
                }
            }
        }
        Ok(plan)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub(crate) fn present(&self, actor: &ActorInstance) -> u64 {
        self.present
            .iter()
            .find(|(id, _)| *id == actor.view().archetype())
            .map_or(0, |(_, mask)| *mask)
    }

    pub(crate) fn available(&self, actor: &ActorInstance) -> u64 {
        self.caps.iter().fold(0, |mask, &(bit, cap)| {
            if actor.has_capability(cap) {
                mask | bit
            } else {
                mask
            }
        })
    }

    pub(crate) fn emit(
        &self,
        input: &PlayerInput,
        actor: &ActorInstance,
        runtime: &ActorRuntime,
        mut emit: impl FnMut(ActorEvent),
    ) {
        for &(bit, ref request) in &self.requests {
            let pressed = input.pressed & bit != 0;
            let released = input.released & bit != 0;
            let held = input.held & bit != 0;
            match *request {
                Request::Edge(trigger, event) => {
                    if match trigger {
                        InputTrigger::Pressed => pressed,
                        InputTrigger::Released => released,
                        InputTrigger::Held => held,
                    } {
                        emit(event);
                    }
                }
                Request::Hold(state, on, off) => {
                    let down = held || (pressed && !released);
                    if actor.is_active(runtime, state) != down {
                        emit(if down { on } else { off });
                    }
                }
                Request::Flight(state) if pressed => {
                    emit(if actor.is_active(runtime, state) {
                        ActorEvent::Land
                    } else {
                        ActorEvent::Fly
                    });
                }
                Request::Flight(_) => {}
            }
        }
    }
}

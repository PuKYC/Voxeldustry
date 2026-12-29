//! 角色行为决策层：ActorRuntime 状态图、能力、动作与回滚适配。
//!
//! 输入层只把折叠后的 `PlayerInput` 翻译成 `ActorMessage`
//! 请求；玩法系统只消费 `ActorInstance` 的移动/动作意图和 `ActorEffects` 的一次性
//! 通知。这里定义本游戏的角色状态图、能力、技能与角色原型。

pub mod abilities;
mod checkpoint;
pub mod components;
pub(crate) mod graph;

pub use crate::gameplay::AttackExecuted;
pub use checkpoint::ActorCheckpoint;
pub use components::{LookDelta, MoveDirection};
pub use graph::{archetype_for_player, build_runtime, capability_id, runtime, ActorArchetype};

use bevy::prelude::*;
use game_engine::actor::{
    ActorInstance, ActorRuntime, EngineActorPlugin, SpawnError, SpawnError::MissingRuntime,
};

/// 安装本游戏角色状态图与上游调度插件。
///
/// `ActorRuntime` 是只读资源；每个角色实体挂一个 `ActorInstance`。
/// 固定帧顺序由 [`EngineActorPlugin`] 约束：`Collect.after(Decision)`、
/// `Simulate.before(Motion)`，保证本 tick 的输入请求在 `Decision` 之后进入
/// 状态机，并在 `Motion` 之前产生最终意图。
pub struct CoreActorPlugin;

/// 幂等安装角色状态图插件（dev 场景插件可在无 profile 测试里调用）。
pub fn ensure_actor_plugin(app: &mut App) {
    if !app.is_plugin_added::<CoreActorPlugin>() {
        app.add_plugins(CoreActorPlugin);
    }
}

impl Plugin for CoreActorPlugin {
    fn build(&self, app: &mut App) {
        if app
            .world()
            .contains_resource::<crate::input::ReadOnlySession>()
        {
            return;
        }
        if !app.world().contains_resource::<ActorRuntime>() {
            app.insert_resource(runtime());
        }
        if !app
            .world()
            .contains_resource::<crate::input::InputBindingPlan>()
        {
            let plan = crate::input::InputBindingPlan::standalone(app.world())
                .expect("独立 Actor 插件的输入绑定必须有效");
            app.insert_resource(plan);
        }
        if !app.is_plugin_added::<EngineActorPlugin>() {
            app.add_plugins(EngineActorPlugin);
        }
        app.init_resource::<crate::input::ActorInputProducers>();
        if app
            .world()
            .get_resource::<bevy::ecs::message::Messages<crate::input::events::InteractRequest>>()
            .is_none()
        {
            app.add_message::<crate::input::events::InteractRequest>();
        }
        app.add_systems(
            FixedUpdate,
            (
                crate::input::adapter::emit_actor_requests
                    .in_set(game_engine::actor::ActorSet::Collect),
                crate::input::adapter::apply_input_state
                    .in_set(game_engine::actor::ActorSet::ApplyEffects),
            ),
        )
        .add_systems(
            FixedPostUpdate,
            crate::input::adapter::update_actor_input_caps
                .run_if(crate::simulation_rules::gate::healthy),
        );
    }
}

/// 给已有实体挂上指定原型的 `ActorInstance`。
///
/// `spawn_actor` 只负责创建实体本身；本辅助函数先生成一个初始实例并导出
/// `ActorParts`，再把它安装到已有的 ECS 实体上（玩家 / 网络头像 / 保存恢复
/// 都已有实体身份）。失败时不会留下半初始化实例。
pub fn attach_actor(
    world: &mut World,
    entity: Entity,
    archetype: game_engine::actor::ArchetypeId,
) -> Result<(), AttachActorError> {
    let temp = game_engine::actor::spawn_actor(world, archetype)?;
    let parts = world
        .get::<ActorInstance>(temp)
        .ok_or(AttachActorError::Spawn(MissingRuntime))?
        .to_parts()
        .map_err(AttachActorError::Capture)?;
    world.despawn(temp);
    let runtime = world
        .get_resource::<ActorRuntime>()
        .ok_or(AttachActorError::Spawn(MissingRuntime))?;
    let instance = ActorInstance::from_parts(runtime, parts).map_err(AttachActorError::Restore)?;
    world.entity_mut(entity).insert(instance);
    Ok(())
}

/// `attach_actor` 的失败原因。
#[derive(Debug)]
pub enum AttachActorError {
    Spawn(SpawnError),
    Capture(game_engine::actor::CaptureError),
    Restore(game_engine::actor::RestoreError),
}

impl From<SpawnError> for AttachActorError {
    fn from(error: SpawnError) -> Self {
        Self::Spawn(error)
    }
}

impl std::fmt::Display for AttachActorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "spawn actor failed: {error}"),
            Self::Capture(error) => write!(f, "capture actor parts failed: {error}"),
            Self::Restore(error) => write!(f, "restore actor parts failed: {error}"),
        }
    }
}

impl std::error::Error for AttachActorError {}

/// 完整状态机检查点仅在固定帧边界捕获，恢复到独立的新 World。
/// 遇到尚未收取的外部消息时返回 PendingExternalMessages，不丢弃任何请求。
pub use game_engine::actor::WorldParts as ActorRollbackState;

#[cfg(test)]
mod tests {
    use super::*;
    use game_engine::actor::{
        ActorEffect, ActorEffects, ActorEvent, ActorMessage, ActorOrder, PermissionSource,
        SourceToken,
    };
    use game_engine::sim::EngineSetPlugin;

    fn actor_app() -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, EngineSetPlugin, EngineActorPlugin));
        let runtime = runtime();
        let player = runtime.archetype_id(ActorArchetype::Player.name()).unwrap();
        app.insert_resource(runtime);
        let entity = game_engine::actor::spawn_actor(app.world_mut(), player).unwrap();
        (app, entity)
    }

    fn send(app: &mut App, target: Entity, sequence: u64, event: ActorEvent) {
        app.world_mut()
            .resource_mut::<bevy::ecs::message::Messages<ActorMessage>>()
            .write(ActorMessage {
                target,
                order: ActorOrder {
                    producer: 0xFFFF_FFFB,
                    sequence,
                },
                event,
            });
    }

    #[test]
    fn jump_and_attack_can_execute_in_the_same_tick() {
        let (mut app, entity) = actor_app();
        let (attack, jump, attack_id) = {
            let runtime = app.world().resource::<game_engine::actor::ActorRuntime>();
            (
                runtime.request_ability("attack").unwrap(),
                runtime.custom_event("jump", 0).unwrap(),
                runtime.ability_id("attack"),
            )
        };
        send(&mut app, entity, 1, attack);
        send(&mut app, entity, 2, jump);
        app.world_mut().run_schedule(FixedUpdate);
        let effects = app.world().resource::<ActorEffects>();
        let mut executed_attack = false;
        let mut jump_signal = false;
        for &(target, effect) in effects.effects() {
            if target != entity {
                continue;
            }
            if let ActorEffect::ActionExecuted(intent) = effect {
                if Some(intent.ability) == attack_id {
                    executed_attack = true;
                }
            }
            if effect == ActorEffect::Signal(abilities::JUMP_SIGNAL) {
                jump_signal = true;
            }
        }
        assert!(executed_attack, "attack should emit ActionExecuted");
        assert!(jump_signal, "jump should emit its signal independently");
        let actor = app.world().get::<ActorInstance>(entity).unwrap();
        assert!(actor.fault().is_none());
    }

    #[test]
    fn blocking_walk_capability_falls_back_to_idle() {
        let (mut app, entity) = actor_app();
        send(&mut app, entity, 1, ActorEvent::Move);
        app.world_mut().run_schedule(FixedUpdate);
        let (run, walk) = {
            let runtime = app.world().resource::<game_engine::actor::ActorRuntime>();
            (
                runtime.state_key("actor.movement.run").unwrap(),
                runtime.capability_id("walk").unwrap(),
            )
        };
        {
            let runtime = app.world().resource::<game_engine::actor::ActorRuntime>();
            assert!(app
                .world()
                .get::<ActorInstance>(entity)
                .unwrap()
                .is_active(runtime, run));
        }
        app.world_mut()
            .resource_mut::<bevy::ecs::message::Messages<game_engine::actor::CapabilityMessage>>()
            .write(game_engine::actor::CapabilityMessage {
                target: entity,
                order: ActorOrder {
                    producer: 0xFFFF_FFFB,
                    sequence: 2,
                },
                update: game_engine::actor::CapabilityUpdate::Set(
                    SourceToken(1),
                    PermissionSource {
                        block_capabilities: vec![walk],
                        ..Default::default()
                    },
                ),
            });
        app.world_mut().run_schedule(FixedUpdate);
        let runtime = app.world().resource::<game_engine::actor::ActorRuntime>();
        let idle = runtime.state_key("actor.movement.idle").unwrap();
        let actor = app.world().get::<ActorInstance>(entity).unwrap();
        assert!(actor.is_active(runtime, idle));
        assert_eq!(actor.movement(), game_engine::actor::MovementIntent::Idle);
    }

    #[test]
    fn same_tick_permissions_drive_motion_look_and_presentation() {
        use crate::input::{jump_mask, move_mask, ActorInputCaps};
        use game_engine::actor::{CapabilityMessage, CapabilityUpdate, MovementIntent};
        use game_engine::input::{ControlledBy, InputSourceId, PlayerInput};
        use game_engine::math::FixedPoint;
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, EngineSetPlugin, CoreActorPlugin));
        let player = archetype_for_player(app.world().resource());
        let entity = game_engine::actor::spawn_actor(app.world_mut(), player).unwrap();
        let one = FixedPoint::from_num(1);
        app.world_mut().entity_mut(entity).insert((
            ControlledBy {
                source: InputSourceId(1),
            },
            PlayerInput {
                pressed: jump_mask(),
                move_y: one,
                look_yaw: one,
                ..PlayerInput::NONE
            },
        ));
        let source = SourceToken(7);
        for sequence in 0..2 {
            let blocked = sequence == 0;
            let update = if blocked {
                CapabilityUpdate::Set(
                    source,
                    PermissionSource {
                        block_capabilities: vec![
                            abilities::cap::WALK,
                            abilities::cap::LOOK,
                            abilities::cap::JUMP,
                        ],
                        ..default()
                    },
                )
            } else {
                CapabilityUpdate::Remove(source)
            };
            app.world_mut().write_message(CapabilityMessage {
                target: entity,
                update,
                order: ActorOrder {
                    producer: 99,
                    sequence,
                },
            });
            app.world_mut().run_schedule(FixedUpdate);
            app.world_mut().run_schedule(FixedPostUpdate);
            let world = app.world();
            let caps = world.get::<ActorInputCaps>(entity).unwrap();
            assert_ne!(caps.present & move_mask(), 0);
            assert_eq!(caps.available & move_mask() == 0, blocked);
            assert_eq!(caps.look, !blocked);
            assert_eq!(world.get::<LookDelta>(entity).unwrap().is_zero(), blocked);
            assert_eq!(
                world.get::<ActorInstance>(entity).unwrap().movement() == MovementIntent::Run,
                !blocked
            );
            assert_eq!(
                world
                    .resource::<ActorEffects>()
                    .effects()
                    .contains(&(entity, ActorEffect::Signal(abilities::JUMP_SIGNAL))),
                !blocked
            );
        }
        app.world_mut().entity_mut(entity).remove::<ControlledBy>();
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            app.world().get::<ActorInstance>(entity).unwrap().movement(),
            MovementIntent::Idle
        );
        assert_eq!(
            *app.world().get::<PlayerInput>(entity).unwrap(),
            PlayerInput::NONE
        );
    }

    #[test]
    fn read_only_skips_actor_simulation() {
        let mut app = App::new();
        app.insert_resource(crate::input::ReadOnlySession)
            .add_plugins(CoreActorPlugin);
        assert!(!app.world().contains_resource::<ActorRuntime>());
        assert!(!app.world().contains_resource::<ActorEffects>());
    }

    #[test]
    fn actor_rollback_preserves_pending_requests_and_does_not_repeat_effects() {
        let (mut app, entity) = actor_app();
        let attack = app
            .world()
            .resource::<ActorRuntime>()
            .request_ability("attack")
            .unwrap();
        send(&mut app, entity, 1, attack);
        assert!(matches!(
            ActorRollbackState::capture(app.world()),
            Err(game_engine::actor::CaptureError::PendingExternalMessages)
        ));
        app.world_mut().run_schedule(FixedUpdate);
        let saved = ActorRollbackState::capture(app.world()).unwrap();
        let mut replay = App::new();
        replay
            .add_plugins((MinimalPlugins, EngineSetPlugin, EngineActorPlugin))
            .insert_resource(runtime());
        let target = replay.world_mut().spawn_empty().id();
        saved
            .try_map_entities(|_| Ok::<_, ()>(target))
            .unwrap()
            .restore(replay.world_mut())
            .unwrap();
        assert_eq!(
            app.world()
                .get::<ActorInstance>(entity)
                .unwrap()
                .to_parts()
                .unwrap(),
            replay
                .world()
                .get::<ActorInstance>(target)
                .unwrap()
                .to_parts()
                .unwrap()
        );
        replay.world_mut().run_schedule(FixedUpdate);
        assert!(!replay
            .world()
            .resource::<ActorEffects>()
            .effects()
            .iter()
            .any(|(_, effect)| matches!(effect, ActorEffect::ActionExecuted(_))));
    }
}

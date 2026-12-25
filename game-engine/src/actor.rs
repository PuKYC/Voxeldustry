//! Actor 状态机适配。状态图和回调由业务层提供，引擎只负责调度。

use crate::sim::EngineSet;
use bevy::prelude::*;

/// 上游状态机 API，供业务层加载状态图、创建实例和收发消息。
pub use actor_runtime::*;

/// 配合 EngineSetPlugin 使用；由宿主插入 ActorRuntime，不要重复安装 ActorRuntimePlugin。
pub struct EngineActorPlugin;

impl Plugin for EngineActorPlugin {
    fn build(&self, app: &mut App) {
        // 上游已串联 Collect 到 Simulate，只约束两端。
        app.add_plugins(ActorRuntimePlugin).configure_sets(
            FixedUpdate,
            (
                ActorSet::Collect.after(EngineSet::Decision),
                ActorSet::Simulate.before(EngineSet::Motion),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::EngineSetPlugin;

    #[test]
    fn motion_sees_decision_in_same_tick() {
        let runtime = prototype().unwrap();
        let player = runtime.archetype_id("player").unwrap();
        let heavy = runtime.request_ability("heavy").unwrap();
        let mut app = App::new();
        app.insert_resource(runtime)
            .add_plugins((EngineSetPlugin, EngineActorPlugin));
        let target = spawn_actor(app.world_mut(), player).unwrap();
        app.add_systems(
            FixedUpdate,
            (
                (move |mut messages: MessageWriter<ActorMessage>| {
                    messages.write(ActorMessage {
                        target,
                        order: ActorOrder {
                            producer: 0,
                            sequence: 1,
                        },
                        event: heavy,
                    });
                })
                .in_set(EngineSet::Decision),
                (|actor: Single<&ActorInstance>| {
                    assert!(actor.fault().is_none());
                    assert!(actor.action().is_some());
                })
                .in_set(EngineSet::Motion),
            ),
        );
        app.world_mut().run_schedule(FixedUpdate);
    }
}

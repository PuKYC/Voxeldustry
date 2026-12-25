//! 死亡：伤害结算 -> Actor 生命周期事件 -> 判定 -> 清理。
use bevy::prelude::*;
use game_engine::actor::{
    ActorInstance, ActorMessage, ActorProducer, ActorRuntime, ExtensionIdAllocator,
};

use crate::privacy::ExactHealth;

#[derive(Resource, Debug, Default)]
pub struct Deaths {
    pub count: u32,
}

/// 每个实体只发一次的 `actor.die` 请求。
#[derive(Resource)]
struct DeathProducer(ActorProducer);

/// 已收到死亡消息、等待 Actor 进入 `actor.dead` 后再销毁的实体。
#[derive(Component)]
struct PendingDespawn;

pub struct DeathPlugin;

impl Plugin for DeathPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Deaths>()
            .init_resource::<ExtensionIdAllocator>()
            .add_message::<DamageEvent>()
            .add_message::<EventDeath>();
        if app
            .world()
            .get_resource::<bevy::ecs::message::Messages<ActorMessage>>()
            .is_none()
        {
            app.add_message::<ActorMessage>();
        }
        let id = app
            .world_mut()
            .resource_mut::<ExtensionIdAllocator>()
            .allocate_producer();
        app.insert_resource(DeathProducer(ActorProducer::new(id)))
            // 阶段顺序由 game-engine 的 EngineSetPlugin 一次 chain：
            // Combat -> Reaction -> Cleanup。
            .add_systems(
                FixedUpdate,
                damage_system.in_set(super::GameplaySet::Combat),
            )
            .add_systems(
                FixedUpdate,
                death_check_system.in_set(super::GameplaySet::Reaction),
            )
            .add_systems(
                FixedUpdate,
                (death_system, finish_pending_deaths)
                    .chain()
                    .in_set(super::GameplaySet::Cleanup),
            );
    }
}

fn damage_system(mut events: MessageReader<DamageEvent>, mut query: Query<&mut ExactHealth>) {
    for damage in events.read() {
        if let Ok(mut health) = query.get_mut(damage.entity) {
            health.current = health.current.saturating_sub(damage.amount);
        }
    }
}

fn death_check_system(
    runtime: Option<Res<ActorRuntime>>,
    query: Query<(Entity, &ExactHealth), (Changed<ExactHealth>, Without<PendingDespawn>)>,
    mut deaths: MessageWriter<EventDeath>,
    mut actor_messages: MessageWriter<ActorMessage>,
    mut producer: ResMut<DeathProducer>,
) {
    for (entity, health) in query.iter() {
        if health.current > 0 {
            continue;
        }
        deaths.write(EventDeath { entity });
        if runtime.is_some() {
            actor_messages.write(ActorMessage {
                target: entity,
                order: producer.0.next_order(),
                event: game_engine::actor::ActorEvent::Die,
            });
        }
    }
}

fn death_system(
    runtime: Option<Res<ActorRuntime>>,
    mut deaths: MessageReader<EventDeath>,
    mut commands: Commands,
    mut counter: ResMut<Deaths>,
    actors: Query<&ActorInstance>,
) {
    for death in deaths.read() {
        let dead_now = match (runtime.as_deref(), actors.get(death.entity)) {
            (Some(runtime), Ok(actor)) => actor.fault().is_some() || actor.is_dead(runtime),
            _ => true,
        };
        if dead_now {
            counter.count += 1;
            commands.entity(death.entity).despawn();
        } else {
            commands.entity(death.entity).insert(PendingDespawn);
        }
    }
}

fn finish_pending_deaths(
    runtime: Option<Res<ActorRuntime>>,
    mut commands: Commands,
    mut counter: ResMut<Deaths>,
    query: Query<(Entity, &ActorInstance), With<PendingDespawn>>,
) {
    let Some(runtime) = runtime else {
        for (entity, _) in &query {
            counter.count += 1;
            commands.entity(entity).despawn();
        }
        return;
    };
    for (entity, actor) in &query {
        if actor.is_dead(&runtime) || actor.fault().is_some() {
            counter.count += 1;
            commands.entity(entity).despawn();
        }
    }
}

/// 造成伤害（瞬时消息）。来源只管写 Health，不判定死亡
#[derive(Message)]
pub struct DamageEvent {
    pub entity: Entity,
    pub amount: i32,
}

/// 死亡（一次性事实，用消息表达，而非 `IsDead` 状态字段）。
#[derive(Message)]
pub struct EventDeath {
    pub entity: Entity,
}

// 血量组件已统一为 `crate::privacy::ExactHealth`：它既是唯一的
// 逻辑真值（本模块的 damage/death 系统直接读写），又作为隐私门控载体
// 注册进 `CorePrivacyScope`。不要在这里再新建第二套 Health。
// 类型文档见 `privacy.rs`。

#[cfg(test)]
mod tests;

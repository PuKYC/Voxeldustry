//! 死亡：结算后受理一次；活 Actor 下一步 Collect 投递，Cleanup 确认并计数。
use bevy::prelude::*;
use game_engine::actor::{
    ActorInstance, ActorMessage, ActorOrder, ActorProducer, ActorRuntime, ActorSet,
    ExtensionIdAllocator,
};
use game_engine::identity::StableEntityId;
use std::collections::BTreeMap;

mod checkpoint;
pub(crate) use checkpoint::DeathCheckpoint;

use crate::privacy::ExactHealth;
use crate::rules::is_authority;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DeathDecision;

#[derive(Message)]
pub(crate) struct DeathRequest(pub Entity);

#[derive(Resource, Debug, Default)]
pub struct Deaths {
    pub count: u32,
}

/// 每个实体只发一次的 `actor.die` 请求。
#[derive(Resource)]
struct DeathProducer(ActorProducer);

/// 已收到死亡消息、等待 Actor 进入 `actor.dead` 后再销毁的实体。
#[derive(Component)]
pub struct PendingDespawn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    Queued,
    Sent(ActorOrder),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingDeath {
    accepted: u64,
    delivery: Delivery,
}

/// 只在权威固定步推进。Queued 一律在受理的下一步到期。
/// 无稳定 ID 的实体仅支持本地模拟，检查点拒绝保存它们。
#[derive(Resource, Default)]
struct PendingDeaths {
    tick: u64,
    entries: BTreeMap<(Option<u64>, Entity), PendingDeath>,
}

pub struct DeathPlugin;

impl Plugin for DeathPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Deaths>()
            .init_resource::<PendingDeaths>()
            .init_resource::<ExtensionIdAllocator>()
            .add_message::<DamageEvent>()
            .add_message::<DeathRequest>()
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
            .configure_sets(
                FixedUpdate,
                DeathDecision.in_set(super::GameplaySet::Reaction),
            )
            .add_systems(
                FixedUpdate,
                (
                    deliver_deaths
                        .in_set(ActorSet::Collect)
                        .before(super::GameplaySet::Combat)
                        .run_if(is_authority),
                    damage_system
                        .in_set(super::GameplaySet::Combat)
                        .run_if(is_authority),
                    commit_death_requests
                        .after(DeathDecision)
                        .in_set(super::GameplaySet::Reaction)
                        .run_if(is_authority),
                    finish_pending_deaths
                        .in_set(super::GameplaySet::Cleanup)
                        .run_if(is_authority),
                ),
            );
        if !crate::rules::install(app) {
            app.add_systems(
                FixedUpdate,
                death_check_system
                    .in_set(DeathDecision)
                    .run_if(is_authority),
            );
        }
    }
}

fn damage_system(
    mut events: MessageReader<DamageEvent>,
    mut query: Query<&mut ExactHealth, Without<PendingDespawn>>,
) {
    for damage in events.read() {
        if let Ok(mut health) = query.get_mut(damage.entity) {
            health.current = health.current.saturating_sub(damage.amount);
        }
    }
}

type ChangedLivingHealth = (Changed<ExactHealth>, Without<PendingDespawn>);

fn death_check_system(
    query: Query<(Entity, &ExactHealth), ChangedLivingHealth>,
    mut requests: MessageWriter<DeathRequest>,
) {
    for (entity, health) in &query {
        if health.current <= 0 {
            requests.write(DeathRequest(entity));
        }
    }
}

fn needs_die(runtime: Option<&ActorRuntime>, actor: Option<&ActorInstance>) -> bool {
    matches!((runtime, actor), (Some(runtime), Some(actor)) if actor.fault().is_none() && !actor.is_dead(runtime))
}

fn commit_death_requests(
    mut requests: MessageReader<DeathRequest>,
    targets: Query<Option<&StableEntityId>, Without<PendingDespawn>>,
    mut commands: Commands,
    mut pending: ResMut<PendingDeaths>,
    mut deaths: MessageWriter<EventDeath>,
) {
    let mut batch: Vec<_> = requests
        .read()
        .filter_map(|&DeathRequest(entity)| {
            let id = targets.get(entity).ok()?;
            Some((id.map(|id| id.0), entity))
        })
        .collect();
    batch.sort_unstable();
    batch.dedup();
    let accepted = pending.tick;
    for (id, entity) in batch {
        let std::collections::btree_map::Entry::Vacant(slot) = pending.entries.entry((id, entity))
        else {
            continue;
        };
        slot.insert(PendingDeath {
            accepted,
            delivery: Delivery::Queued,
        });
        commands.entity(entity).try_insert(PendingDespawn);
        deaths.write(EventDeath { entity });
    }
}

fn deliver_deaths(
    mut pending: ResMut<PendingDeaths>,
    runtime: Option<Res<ActorRuntime>>,
    actors: Query<&ActorInstance>,
    mut actor_messages: MessageWriter<ActorMessage>,
    mut producer: ResMut<DeathProducer>,
) {
    pending.tick += 1;
    for (&(_, entity), record) in &mut pending.entries {
        if record.delivery == Delivery::Queued
            && needs_die(runtime.as_deref(), actors.get(entity).ok())
        {
            let order = producer.0.next_order();
            actor_messages.write(ActorMessage {
                target: entity,
                order,
                event: game_engine::actor::ActorEvent::Die,
            });
            record.delivery = Delivery::Sent(order);
        }
    }
}

fn finish_pending_deaths(
    runtime: Option<Res<ActorRuntime>>,
    mut commands: Commands,
    query: Query<Option<&ActorInstance>, With<PendingDespawn>>,
    mut pending: ResMut<PendingDeaths>,
) {
    let tick = pending.tick;
    pending.entries.retain(|&(id, entity), record| {
        let Ok(actor) = query.get(entity) else {
            return false;
        };
        if needs_die(runtime.as_deref(), actor) {
            if tick == record.accepted + 1 {
                error!("actor.die 未确认: stable_id={id:?} entity={entity:?} tick={tick} delivery={:?}", record.delivery);
            }
            return true;
        }
        commands.queue(move |world: &mut World| {
            if world.try_despawn(entity).is_ok() {
                world.resource_mut::<Deaths>().count += 1;
            }
        });
        false
    });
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
